//! `agora games instance plugins ...` (MASTER_SPEC §26.6): thin CLI adapter over
//! `agora_core::game_plugins` and `agora_core::game_load_order`.

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum PluginRuleCmd {
    /// Make one plugin load after another.
    Add {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        item: String,
        /// The plugin it must load after.
        #[arg(long)]
        after: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// List this instance's load-after rules, including unused ones.
    List {
        /// Instance ID.
        instance_id: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Remove a load-after rule.
    Remove {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        item: String,
        /// The plugin it must load after.
        #[arg(long)]
        after: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
}

impl PluginRuleCmd {
    fn instance_id(&self) -> &str {
        match self {
            PluginRuleCmd::Add { instance_id, .. }
            | PluginRuleCmd::List { instance_id, .. }
            | PluginRuleCmd::Remove { instance_id, .. } => instance_id,
        }
    }

    fn list_id(&self) -> Option<String> {
        match self {
            PluginRuleCmd::Add { list, .. }
            | PluginRuleCmd::List { list, .. }
            | PluginRuleCmd::Remove { list, .. } => list.clone(),
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum InstancePluginsCmd {
    /// Activate a plugin in an instance's plugin list.
    Enable {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        name: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Deactivate a plugin in an instance's plugin list (it stays listed).
    Disable {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        name: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Sort the plugin list so every master comes before the plugins that need it.
    Sort {
        /// Instance ID.
        instance_id: String,
        /// Print the moves without writing the list.
        #[arg(long)]
        dry_run: bool,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Move a plugin to a position, or before or after another plugin.
    Move {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        plugin: String,
        /// Move to this 1-based position in the list (always-loaded plugins count).
        #[arg(long)]
        to: Option<usize>,
        /// Move to just before this plugin.
        #[arg(long)]
        before: Option<String>,
        /// Move to just after this plugin.
        #[arg(long)]
        after: Option<String>,
        /// Allow the move to remove a load-after rule it would break.
        #[arg(long)]
        break_rule: bool,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Lock a plugin's place, so sort and move leave it where it is.
    Lock {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        plugin: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Unlock a plugin's place, so sort and move may move it again.
    Unlock {
        /// Instance ID.
        instance_id: String,
        /// Plugin file name, e.g. SkyUI_SE.esp.
        plugin: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Print the load order findings. Exits 1 only when a launch would refuse; warnings exit 0.
    Check {
        /// Instance ID.
        instance_id: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
        /// Name each move LOOT would make, not just how many.
        #[arg(long)]
        verbose: bool,
    },
    /// Update the list's sorting data, if the list supports it.
    Masterlist {
        /// Instance ID.
        instance_id: String,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Show the record changes one plugin's changes replace, or another plugin replaces.
    Conflicts {
        /// Instance ID.
        instance_id: String,
        /// Show only pairs that name this plugin.
        #[arg(long)]
        plugin: Option<String>,
        /// Let this plugin, which currently loses, win over the other.
        #[arg(long)]
        let_win: Option<String>,
        /// Keep the plugin that currently wins over the other.
        #[arg(long)]
        keep: Option<String>,
        /// The other plugin of the pair named by --let-win or --keep.
        #[arg(long)]
        over: Option<String>,
        /// Load order id; the game's first list when omitted.
        #[arg(long)]
        list: Option<String>,
    },
    /// Keep, add or remove the rules that make one plugin load after another.
    Rule {
        #[command(subcommand)]
        action: PluginRuleCmd,
    },
}

impl InstancePluginsCmd {
    /// Sort, move, lock, unlock and check: the load order commands, not enable or disable.
    pub(crate) fn is_load_order_command(&self) -> bool {
        matches!(
            self,
            InstancePluginsCmd::Sort { .. }
                | InstancePluginsCmd::Move { .. }
                | InstancePluginsCmd::Lock { .. }
                | InstancePluginsCmd::Unlock { .. }
                | InstancePluginsCmd::Check { .. }
                | InstancePluginsCmd::Masterlist { .. }
                | InstancePluginsCmd::Conflicts { .. }
                | InstancePluginsCmd::Rule { .. }
        )
    }
}

pub(crate) fn run_plugins_command(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    instance_id: Option<String>,
    action: Option<InstancePluginsCmd>,
    while_running: bool,
) -> anyhow::Result<()> {
    let (instance_id, toggle, list_id) = match (instance_id, action) {
        (Some(id), None) => (id, None, None),
        (
            None,
            Some(InstancePluginsCmd::Enable {
                instance_id,
                name,
                list,
            }),
        ) => (instance_id, Some((name, true)), list),
        (
            None,
            Some(InstancePluginsCmd::Disable {
                instance_id,
                name,
                list,
            }),
        ) => (instance_id, Some((name, false)), list),
        _ => {
            eprintln!("Error: name an instance: agora games instance plugins <instance>");
            std::process::exit(2);
        }
    };
    let fail = |message: String| -> ! {
        if json {
            let out = serde_json::json!({
                "status": "error",
                "error": message,
                "exitCode": 1,
            });
            eprintln!("{}", serde_json::to_string_pretty(&out).unwrap_or(message));
        } else {
            eprintln!("Error: {message}");
        }
        std::process::exit(1);
    };
    let record = match agora_core::game_instance::get(ctx, &instance_id)? {
        Some(r) => r,
        None => fail(format!("Instance '{instance_id}' not found.")),
    };
    let game_def = ctx
        .games
        .game(&record.game)
        .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;
    match toggle {
        None => {
            match agora_core::game_load_order::order_in(
                ctx,
                &instance_id,
                game_def,
                list_id.as_deref(),
            ) {
                Ok(order) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&order)?);
                    } else {
                        print_load_order(&instance_id, &order);
                    }
                }
                Err(e) => fail(e.to_string()),
            }
        }
        Some((name, active)) => {
            match agora_core::game_plugins::set_active_in_while_running(
                ctx,
                &instance_id,
                game_def,
                list_id.as_deref(),
                &name,
                active,
                while_running,
            ) {
                Ok(changed) => {
                    let state = if active { "active" } else { "inactive" };
                    if json {
                        let out = serde_json::json!({
                            "status": "ok",
                            "instance_id": instance_id,
                            "plugin": name,
                            "active": active,
                            "changed": changed,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else if changed {
                        println!("'{name}' is now {state} in instance '{instance_id}'.");
                    } else {
                        println!("'{name}' was already {state} in instance '{instance_id}'.");
                    }
                }
                Err(e) => fail(e.to_string()),
            }
        }
    }
    Ok(())
}

/// The load order findings a launch prints or refuses with, one per line.
pub(crate) fn print_load_order_findings(findings: &[agora_core::game_load_order::Finding]) {
    for finding in findings {
        eprintln!("  - {}", finding.message());
    }
}

/// The line that says how to fix a late master, when the findings have one. The game can start
/// with a plugin before its master, but the plugin's references may resolve wrongly. Point at
/// `plugins sort` only when it could actually move the master; a locked or always-loaded master
/// has to be unlocked or moved by hand.
pub(crate) fn sort_hint(
    instance_id: &str,
    findings: &[agora_core::game_load_order::Finding],
) -> Option<String> {
    use agora_core::game_load_order::{Finding, MasterProblem};
    let mut movable = false;
    let mut stuck = false;
    for finding in findings {
        if let Finding::MasterNotEarlier {
            problem: MasterProblem::Later,
            movable: can_move,
            ..
        } = finding
        {
            if *can_move {
                movable = true;
            } else {
                stuck = true;
            }
        }
    }
    let mut lines = Vec::new();
    if movable {
        lines.push(format!(
            "Warning: a plugin loads before its master. 'agora games instance plugins sort {instance_id}' moves the master up, since the plugin's references may resolve wrongly until it does."
        ));
    }
    if stuck {
        lines.push(format!(
            "Warning: a plugin loads before its master, and one of them is locked or always loaded, so 'agora games instance plugins sort {instance_id}' cannot move it. Unlock it, or move the master above the plugin by hand."
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The one command that acts on each of these findings, for this instance.
///
/// Core's findings say what is wrong and name no command, because the desktop shows the same
/// words; the CLI is where a command belongs. Which command comes from the finding's own shape —
/// a sorter's moves, or the `Fix` a list-level finding carries — never from its text.
pub(crate) fn finding_hints(
    instance_id: &str,
    findings: &[agora_core::game_load_order::Finding],
) -> Vec<String> {
    use agora_core::game_load_order::{Finding, Fix};
    let mut lines: Vec<String> = Vec::new();
    for finding in findings {
        let line = match finding {
            Finding::SorterMoves { moves, .. } if !moves.is_empty() => {
                format!("Run 'agora games instance plugins sort {instance_id}' to apply them.")
            }
            Finding::ListLevel {
                fix: Some(Fix::ShowConflicts),
                ..
            } => format!("Run 'agora games instance plugins conflicts {instance_id}' to see them."),
            Finding::ListLevel {
                fix: Some(Fix::DownloadMasterlist),
                ..
            } => format!(
                "Run 'agora games instance plugins masterlist {instance_id}' to download one."
            ),
            _ => continue,
        };
        // One line per command, however many findings ask for it.
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

/// What to do about a launch the plugin load order refuses. An inactive master is enabled;
/// only a master that is merely out of order is sorted.
pub(crate) fn launch_refusal_hint(
    instance_id: &str,
    findings: &[agora_core::game_load_order::Finding],
) -> String {
    use agora_core::game_load_order::{Finding, MasterProblem};
    let mut inactive: Vec<&str> = Vec::new();
    let mut late = false;
    let mut stuck = false;
    for finding in findings {
        if let Finding::MasterNotEarlier {
            master,
            problem,
            movable,
            ..
        } = finding
        {
            match problem {
                MasterProblem::Inactive => {
                    if !inactive.contains(&master.as_str()) {
                        inactive.push(master);
                    }
                }
                MasterProblem::Later => {
                    if *movable {
                        late = true;
                    } else {
                        stuck = true;
                    }
                }
                MasterProblem::Missing => {}
            }
        }
    }
    let mut hints = Vec::new();
    for master in inactive {
        hints.push(format!(
            "Run 'agora games instance plugins enable {instance_id} {master}' to enable the inactive master."
        ));
    }
    if late {
        hints.push(format!(
            "Run 'agora games instance plugins sort {instance_id}' to put a late master above its plugin."
        ));
    }
    if stuck {
        hints.push(format!(
            "The late master above is locked or always loaded, so 'agora games instance plugins sort {instance_id}' cannot move it: unlock it, or move it by hand."
        ));
    }
    if hints.is_empty() {
        hints.push(format!(
            "Run 'agora games instance plugins check {instance_id}' for the full list."
        ));
    }
    format!(
        "{} Or pass --launch-anyway to start the game anyway.",
        hints.join(" ")
    )
}

/// The instance's effective load order, one plugin per line: position, state, the master and
/// the game's badges for it, the lock, who put the line there, and the name.
fn print_load_order(instance_id: &str, order: &agora_core::game_load_order::LoadOrder) {
    if !order.exists {
        println!(
            "Instance '{instance_id}' has no plugin list yet; it is created when the instance is deployed."
        );
    }
    if order.entries.is_empty() {
        if order.exists {
            println!("Instance '{instance_id}' plugin list is empty.");
        }
        return;
    }
    println!(
        "{:>3}  {:<8}  {:<12}  {:<6}  {:<7}  name",
        "#", "state", "badges", "lock", "from"
    );
    for (index, e) in order.entries.iter().enumerate() {
        let state = if e.implicit {
            "always"
        } else if e.active {
            "active"
        } else {
            "inactive"
        };
        let badges = if e.badges.is_empty() {
            "-".to_string()
        } else {
            e.badges.join(",")
        };
        let lock = if e.locked { "locked" } else { "" };
        let from = if e.implicit {
            "game"
        } else if e.managed {
            "managed"
        } else {
            "yours"
        };
        let note = if !e.present { " (missing)" } else { "" };
        println!(
            "{:>3}  {:<8}  {:<12}  {:<6}  {:<7}  {}{}",
            index + 1,
            state,
            badges,
            lock,
            from,
            e.name,
            note
        );
    }
    if order.findings.is_empty() {
        println!("No findings.");
    }
    for finding in &order.findings {
        println!("! {}", finding.message());
    }
}

/// `games instance plugins sort|move|lock|unlock|check`: the load order of a Creation Engine
/// game's plugin list (MASTER_SPEC §26.6).
pub(crate) fn plugins_load_order_command(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    cmd: InstancePluginsCmd,
    while_running: bool,
) -> anyhow::Result<()> {
    use agora_core::game_load_order::{self as load_order, MoveTarget};

    let fail = |message: String| -> ! {
        if json {
            let out = serde_json::json!({
                "status": "error",
                "error": message,
                "exitCode": 1,
            });
            eprintln!("{}", serde_json::to_string_pretty(&out).unwrap_or(message));
        } else {
            eprintln!("Error: {message}");
        }
        std::process::exit(1);
    };

    let instance_id = match &cmd {
        InstancePluginsCmd::Sort { instance_id, .. }
        | InstancePluginsCmd::Move { instance_id, .. }
        | InstancePluginsCmd::Lock { instance_id, .. }
        | InstancePluginsCmd::Unlock { instance_id, .. }
        | InstancePluginsCmd::Check { instance_id, .. }
        | InstancePluginsCmd::Masterlist { instance_id, .. }
        | InstancePluginsCmd::Conflicts { instance_id, .. } => instance_id.clone(),
        InstancePluginsCmd::Rule { action } => action.instance_id().to_string(),
        InstancePluginsCmd::Enable { .. } | InstancePluginsCmd::Disable { .. } => {
            fail("not a load order command".to_string())
        }
    };
    let list_id = match &cmd {
        InstancePluginsCmd::Sort { list, .. }
        | InstancePluginsCmd::Move { list, .. }
        | InstancePluginsCmd::Lock { list, .. }
        | InstancePluginsCmd::Unlock { list, .. }
        | InstancePluginsCmd::Check { list, .. }
        | InstancePluginsCmd::Masterlist { list, .. }
        | InstancePluginsCmd::Conflicts { list, .. } => list.clone(),
        InstancePluginsCmd::Rule { action } => action.list_id(),
        InstancePluginsCmd::Enable { .. } | InstancePluginsCmd::Disable { .. } => None,
    };
    let record = match agora_core::game_instance::get(ctx, &instance_id)? {
        Some(r) => r,
        None => fail(format!("Instance '{instance_id}' not found.")),
    };
    let game_def = ctx
        .games
        .game(&record.game)
        .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;

    let locking = matches!(cmd, InstancePluginsCmd::Lock { .. });
    match cmd {
        InstancePluginsCmd::Sort { dry_run, .. } => {
            match load_order::sort_and_order_in_while_running(
                ctx,
                &instance_id,
                game_def,
                list_id.as_deref(),
                dry_run,
                while_running,
            ) {
                Ok((report, order)) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        if report.moves.is_empty() {
                            println!(
                                "Nothing to move: every master already comes before the plugins that need it."
                            );
                        }
                        for m in &report.moves {
                            println!("Move '{}' from position {} to {}.", m.plugin, m.from, m.to);
                        }
                        if !report.moves.is_empty() {
                            println!(
                                "{}",
                                if report.written {
                                    "Plugin list written."
                                } else {
                                    "Dry run: nothing was written."
                                }
                            );
                        }
                        for b in &report.blocked {
                            println!(
                                "Cannot fix: '{}' loads above its master '{}', and the sort cannot move either one without breaking another master.",
                                b.plugin, b.master
                            );
                        }
                        if let Some(message) = &report.message {
                            println!("{message}");
                        }
                        for note in &order.notes {
                            if note.plugin.is_empty() {
                                println!("Note: {}", note.message);
                            } else {
                                println!("Note for '{}': {}", note.plugin, note.message);
                            }
                        }
                    }
                }
                Err(e) => fail(e.to_string()),
            }
        }
        InstancePluginsCmd::Masterlist { .. } => {
            match load_order::update_sorter(ctx, &instance_id, game_def, list_id.as_deref()) {
                Ok(Some(status)) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&status)?);
                    } else {
                        println!("Updated at {}.", status.fetched_at);
                    }
                }
                Ok(None) => fail(
                    "This list has no sorting update to run, so there is nothing to update."
                        .to_string(),
                ),
                Err(e) => fail(e.to_string()),
            }
        }
        InstancePluginsCmd::Move {
            plugin,
            to,
            before,
            after,
            break_rule,
            ..
        } => {
            let target = match (to, before, after) {
                (Some(position), None, None) => MoveTarget::Position(position),
                (None, Some(other), None) => MoveTarget::Before(other),
                (None, None, Some(other)) => MoveTarget::After(other),
                _ => fail("name one target: --to N, --before PLUGIN or --after PLUGIN".to_string()),
            };
            let result = if break_rule {
                load_order::move_plugin_in_breaking_rules_while_running(
                    ctx,
                    &instance_id,
                    game_def,
                    list_id.as_deref(),
                    &plugin,
                    &target,
                    while_running,
                )
            } else {
                load_order::move_plugin_in_while_running(
                    ctx,
                    &instance_id,
                    game_def,
                    list_id.as_deref(),
                    &plugin,
                    &target,
                    while_running,
                )
            };
            match result {
                Ok(report) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else if report.written {
                        println!(
                            "Moved '{}' from position {} to {}.",
                            report.plugin, report.from, report.to
                        );
                    } else {
                        println!("'{}' is already at position {}.", report.plugin, report.to);
                    }
                    for rule in &report.removed_rules {
                        println!(
                            "Removed the rule that '{}' loads after '{}', because the move broke it.",
                            rule.item, rule.after
                        );
                    }
                }
                Err(load_order::LoadOrderError::BreaksRule { item, after, .. }) => fail(format!(
                    "There is a rule that '{item}' loads after '{after}', and this move breaks it. \
                     Run 'agora games instance plugins rule remove {instance_id} {item} --after {after}' \
                     to remove the rule, or pass --break-rule."
                )),
                Err(e) => fail(e.to_string()),
            }
        }
        InstancePluginsCmd::Lock { plugin, .. } | InstancePluginsCmd::Unlock { plugin, .. } => {
            match agora_core::game_plugins::set_locked_in_while_running(
                ctx,
                &instance_id,
                game_def,
                list_id.as_deref(),
                &plugin,
                locking,
                while_running,
            ) {
                Ok(changed) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "ok",
                            "instance_id": instance_id,
                            "plugin": plugin,
                            "locked": locking,
                            "changed": changed,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        let word = match (locking, changed) {
                            (true, true) => "is now locked",
                            (true, false) => "was already locked",
                            (false, true) => "is now unlocked",
                            (false, false) => "was not locked",
                        };
                        println!("'{plugin}' {word} in instance '{instance_id}'.");
                    }
                }
                Err(e) => fail(e.to_string()),
            }
        }
        InstancePluginsCmd::Check { verbose, .. } => {
            match load_order::check_in(ctx, &instance_id, game_def, list_id.as_deref()) {
                Ok(findings) => {
                    // Only a finding a launch refuses for exits 1; warnings are printed and exit 0.
                    let refuses = findings.iter().any(load_order::Finding::refuses_launch);
                    let status = if refuses {
                        "findings"
                    } else if findings.is_empty() {
                        "ok"
                    } else {
                        "warnings"
                    };
                    if json {
                        let out = serde_json::json!({
                            "status": status,
                            "instance_id": instance_id,
                            "findings": findings,
                            "exitCode": if refuses { 1 } else { 0 },
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else if findings.is_empty() {
                        println!("No findings: the load order satisfies the game's rules.");
                    } else {
                        for f in &findings {
                            println!("- {}", f.message());
                            if verbose {
                                if let load_order::Finding::SorterMoves { moves, .. } = f {
                                    for line in sorter_move_lines(moves) {
                                        println!("{line}");
                                    }
                                }
                            }
                        }
                        if let Some(hint) = sort_hint(&instance_id, &findings) {
                            println!("{hint}");
                        }
                        for hint in finding_hints(&instance_id, &findings) {
                            println!("{hint}");
                        }
                    }
                    if refuses {
                        std::process::exit(1);
                    }
                }
                Err(e) => fail(e.to_string()),
            }
        }
        InstancePluginsCmd::Conflicts {
            plugin,
            let_win,
            keep,
            over,
            ..
        } => {
            let action = match (let_win.as_deref(), keep.as_deref(), over.as_deref()) {
                (None, None, None) => None,
                (Some(loser), None, Some(winner)) => Some(ConflictAction {
                    winner: winner.to_string(),
                    loser: loser.to_string(),
                    let_loser_win: true,
                }),
                (None, Some(winner), Some(loser)) => Some(ConflictAction {
                    winner: winner.to_string(),
                    loser: loser.to_string(),
                    let_loser_win: false,
                }),
                _ => fail(
                    "use either --let-win <loser> --over <winner>, or --keep <winner> --over <loser>"
                        .to_string(),
                ),
            };
            let report =
                match load_order::refresh_overlaps(ctx, &instance_id, game_def, list_id.as_deref())
                {
                    Ok(report) => report,
                    Err(e) => fail(overlap_failure_message(e)),
                };
            let action_json = match &action {
                None => None,
                Some(action) => {
                    let pair = report.pairs.iter().find(|pair| {
                        pair.winner.eq_ignore_ascii_case(&action.winner)
                            && pair.loser.eq_ignore_ascii_case(&action.loser)
                    });
                    if pair.is_none() {
                        fail(format!(
                            "There is no conflict where '{}' replaces changes made by '{}'.",
                            action.winner, action.loser
                        ));
                    }
                    let (item, after) = if action.let_loser_win {
                        (action.loser.as_str(), action.winner.as_str())
                    } else {
                        (action.winner.as_str(), action.loser.as_str())
                    };
                    let added = match load_order::add_load_after_rule(
                        ctx,
                        &instance_id,
                        game_def,
                        list_id.as_deref(),
                        item,
                        after,
                    ) {
                        Ok(added) => added,
                        Err(e) => fail(e.to_string()),
                    };
                    let mut moved = None;
                    if action.let_loser_win {
                        match load_order::move_plugin_in(
                            ctx,
                            &instance_id,
                            game_def,
                            list_id.as_deref(),
                            &action.loser,
                            &MoveTarget::After(action.winner.clone()),
                        ) {
                            Ok(report) => moved = Some(report),
                            Err(e) => {
                                if added {
                                    let _ = load_order::remove_load_after_rule(
                                        ctx,
                                        &instance_id,
                                        game_def,
                                        list_id.as_deref(),
                                        item,
                                        after,
                                    );
                                }
                                fail(format!(
                                    "The rule was not kept, because the move failed: {e}"
                                ));
                            }
                        }
                    }
                    Some(serde_json::json!({
                        "rule_added": added,
                        "rule": { "item": item, "after": after },
                        "moved": moved,
                    }))
                }
            };
            // Re-read after the action so the report says what the player now has.
            let report = if action.is_some() {
                match load_order::refresh_overlaps(ctx, &instance_id, game_def, list_id.as_deref())
                {
                    Ok(report) => report,
                    Err(e) => fail(overlap_failure_message(e)),
                }
            } else {
                report
            };
            if json {
                let mut out = serde_json::json!({
                    "status": "ok",
                    "instance_id": instance_id,
                    "conflicts": report.conflicts(),
                    "pairs": report.pairs,
                    "patched": report.patched,
                    "decided": report.decided,
                    "decided_pairs": report.decided_pairs,
                    "implicit_pairs": report.implicit_pairs,
                    "notes": report.notes,
                });
                if let Some(action) = action_json {
                    if let Some(object) = out.as_object_mut() {
                        object.insert("action".to_string(), action);
                    }
                }
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                if let Some(action) = &action {
                    let item = if action.let_loser_win {
                        &action.loser
                    } else {
                        &action.winner
                    };
                    let after = if action.let_loser_win {
                        &action.winner
                    } else {
                        &action.loser
                    };
                    println!("Rule set: '{item}' loads after '{after}'.");
                    if action.let_loser_win {
                        println!("Moved '{}' after '{}'.", action.loser, action.winner);
                    }
                }
                print_overlap_report(&instance_id, &report, plugin.as_deref());
            }
        }
        InstancePluginsCmd::Rule { action } => match action {
            PluginRuleCmd::List { .. } => {
                let views = match load_order::load_after_rule_views(
                    ctx,
                    &instance_id,
                    game_def,
                    list_id.as_deref(),
                ) {
                    Ok(views) => views,
                    Err(e) => fail(e.to_string()),
                };
                if json {
                    let out = serde_json::json!({
                        "status": "ok",
                        "instance_id": instance_id,
                        "rules": views,
                    });
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else if views.is_empty() {
                    println!("No load-after rules are set for instance '{instance_id}'.");
                } else {
                    for view in &views {
                        match &view.unused {
                            None => println!("'{}' loads after '{}'.", view.item, view.after),
                            Some(missing) => println!(
                                "'{}' loads after '{}' (unused: '{missing}' is not in the list).",
                                view.item, view.after
                            ),
                        }
                    }
                }
            }
            PluginRuleCmd::Add { item, after, .. } => {
                let added = match load_order::add_load_after_rule(
                    ctx,
                    &instance_id,
                    game_def,
                    list_id.as_deref(),
                    &item,
                    &after,
                ) {
                    Ok(added) => added,
                    Err(e) => fail(e.to_string()),
                };
                if json {
                    let out = serde_json::json!({
                        "status": "ok",
                        "instance_id": instance_id,
                        "changed": added,
                        "rule": { "item": item, "after": after },
                    });
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else if added {
                    println!("Added rule: '{item}' loads after '{after}'.");
                } else {
                    println!("That rule is already set: '{item}' loads after '{after}'.");
                }
            }
            PluginRuleCmd::Remove { item, after, .. } => {
                let removed = match load_order::remove_load_after_rule(
                    ctx,
                    &instance_id,
                    game_def,
                    list_id.as_deref(),
                    &item,
                    &after,
                ) {
                    Ok(removed) => removed,
                    Err(e) => fail(e.to_string()),
                };
                if !removed {
                    fail(format!(
                        "No rule says '{item}' loads after '{after}' in instance '{instance_id}'."
                    ));
                }
                if json {
                    let out = serde_json::json!({
                        "status": "ok",
                        "instance_id": instance_id,
                        "removed": true,
                        "rule": { "item": item, "after": after },
                    });
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!("Removed rule: '{item}' no longer has to load after '{after}'.");
                }
            }
        },
        InstancePluginsCmd::Enable { .. } | InstancePluginsCmd::Disable { .. } => {
            fail("not a load order command".to_string())
        }
    }
    Ok(())
}

/// One of the two actions a conflict offers.
struct ConflictAction {
    winner: String,
    loser: String,
    /// True for "let the loser win", which also moves it; false for "keep this order".
    let_loser_win: bool,
}

/// A failed overlaps check, in plain words. A hook that cannot run, or a reply core cannot trust,
/// is "could not check", never "no conflicts".
fn overlap_failure_message(error: agora_core::game_load_order::LoadOrderError) -> String {
    use agora_core::game_load_order::LoadOrderError;
    match error {
        LoadOrderError::NoOverlaps(list) => format!(
            "This list ('{list}') declares no overlaps reader, so conflicts cannot be checked."
        ),
        other => format!("Conflicts could not be checked: {other}"),
    }
}

/// The moves LOOT would make, one line each, for `plugins check --verbose`.
fn sorter_move_lines(moves: &[agora_core::game_load_order::SortMove]) -> Vec<String> {
    moves
        .iter()
        .map(|movement| {
            format!(
                "  - '{}' moves from position {} to {}.",
                movement.plugin, movement.from, movement.to
            )
        })
        .collect()
}

/// What a plugin filter says about one plugin: each pair it wins or loses, and the pairs the
/// player's own rule decides. Returned as lines so the wording can be tested without stdout.
fn overlap_plugin_lines(
    name: &str,
    report: &agora_core::game_load_order::OverlapReport,
) -> Vec<String> {
    let wins = report.wins_over(name);
    let loses = report.losers_of(name);
    let decided_wins = report.decided_wins_over(name);
    let decided_loses = report.decided_losers_of(name);
    if wins.is_empty() && loses.is_empty() && decided_wins.is_empty() && decided_loses.is_empty() {
        return vec![format!(
            "'{name}' neither wins nor loses any record changes."
        )];
    }
    let mut lines = Vec::new();
    for (other, count) in &wins {
        lines.push(format!(
            "'{name}' replaces {} change{} made by '{other}'.",
            count,
            if *count == 1 { "" } else { "s" }
        ));
    }
    for (other, count) in &loses {
        lines.push(format!(
            "'{name}' loses {} change{} to '{other}'.",
            count,
            if *count == 1 { "" } else { "s" }
        ));
    }
    for (other, count) in &decided_wins {
        lines.push(format!(
            "'{name}' replaces {} change{} made by '{other}', as your rule decides.",
            count,
            if *count == 1 { "" } else { "s" }
        ));
    }
    for (other, count) in &decided_loses {
        lines.push(format!(
            "'{name}' loses {} change{} to '{other}' by your choice.",
            count,
            if *count == 1 { "" } else { "s" }
        ));
    }
    lines
}

/// The summary line for pairs a patch handles and pairs a rule decides, when there are any.
fn overlap_patch_line(report: &agora_core::game_load_order::OverlapReport) -> Option<String> {
    if report.patched == 0 && report.decided == 0 {
        return None;
    }
    Some(format!(
        "{} pair{} {} handled by a patch; {} decided by your rules.",
        report.patched,
        if report.patched == 1 { "" } else { "s" },
        if report.patched == 1 { "is" } else { "are" },
        report.decided
    ))
}

/// Print one overlaps report. A plugin filter shows only the pairs that name it, and says what it
/// wins and loses.
fn print_overlap_report(
    instance_id: &str,
    report: &agora_core::game_load_order::OverlapReport,
    plugin: Option<&str>,
) {
    let pairs: Vec<&agora_core::game_load_order::ConflictPair> = match plugin {
        Some(name) => report
            .pairs
            .iter()
            .filter(|pair| {
                pair.winner.eq_ignore_ascii_case(name) || pair.loser.eq_ignore_ascii_case(name)
            })
            .collect(),
        None => report.pairs.iter().collect(),
    };
    let conflicts: usize = pairs.iter().map(|pair| pair.count).sum();
    if let Some(name) = plugin {
        for line in overlap_plugin_lines(name, report) {
            println!("{line}");
        }
    }
    if pairs.is_empty() {
        println!("No plugin conflicts: every record the active plugins change agrees, is patched, or is decided by your rules.");
    } else {
        println!(
            "{conflicts} conflict{} between {} pair{} of plugins:",
            if conflicts == 1 { "" } else { "s" },
            pairs.len(),
            if pairs.len() == 1 { "" } else { "s" }
        );
        for pair in &pairs {
            let labels: Vec<&str> = pair
                .labels
                .iter()
                .take(agora_core::game_load_order::CONFLICT_LABELS)
                .map(String::as_str)
                .collect();
            if pair.count == 1 && labels.len() == 1 {
                println!(
                    "'{}' replaces 1 change made by '{}' ({}).",
                    pair.winner, pair.loser, labels[0]
                );
            } else {
                println!(
                    "'{}' replaces {} change{} made by '{}':",
                    pair.winner,
                    pair.count,
                    if pair.count == 1 { "" } else { "s" },
                    pair.loser
                );
                for label in &labels {
                    println!("  - {label}");
                }
                let more = pair.count.saturating_sub(labels.len());
                if more > 0 {
                    println!("  ... and {more} more.");
                }
            }
        }
    }
    if let Some(line) = overlap_patch_line(report) {
        println!("{line}");
    }
    if report.implicit_pairs > 0 {
        println!(
            "{} pair{} between the game's own files, which nobody can reorder.",
            report.implicit_pairs,
            if report.implicit_pairs == 1 { "" } else { "s" }
        );
    }
    for note in &report.notes {
        if note.plugin.is_empty() {
            println!("Note: {}", note.message);
        } else {
            println!("Note for '{}': {}", note.plugin, note.message);
        }
    }
    let _ = instance_id;
}

/// Say what a deploy changed in the instance's plugin list.
pub(crate) fn print_plugin_sync(report: &agora_core::game_plugins::PluginSyncReport) {
    print_plugin_sync_changes(report);
    for w in &report.warnings {
        eprintln!("Warning: {w}");
    }
}

pub(crate) fn print_plugin_sync_changes(report: &agora_core::game_plugins::PluginSyncReport) {
    if !report.added.is_empty() {
        println!("Plugin list: activated {}.", report.added.join(", "));
    }
    if !report.removed.is_empty() {
        println!("Plugin list: removed {}.", report.removed.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        finding_hints, launch_refusal_hint, overlap_patch_line, overlap_plugin_lines,
        sorter_move_lines,
    };

    /// Every finding that has a command gets its own line, once, with this instance in it. Core's
    /// findings name no command because the desktop shows the same words (b68f2ef8).
    #[test]
    fn each_finding_with_a_command_names_it_once() {
        use agora_core::game_load_order::{Finding, Fix, SortMove};
        let findings = vec![
            Finding::SorterMoves {
                list: "plugins".into(),
                instance: "skyrim".into(),
                moves: vec![SortMove {
                    plugin: "Patch.esp".into(),
                    from: 3,
                    to: 1,
                }],
            },
            Finding::ListLevel {
                message: "Info: 2 conflicts between 1 pair of plugins.".into(),
                items: Vec::new(),
                refuses: false,
                fix: Some(Fix::ShowConflicts),
            },
            Finding::ListLevel {
                message: "Info: No LOOT masterlist is saved yet.".into(),
                items: Vec::new(),
                refuses: false,
                fix: Some(Fix::DownloadMasterlist),
            },
            // A second finding asking for the same command adds no second line.
            Finding::ListLevel {
                message: "Info: No LOOT masterlist is saved yet.".into(),
                items: Vec::new(),
                refuses: false,
                fix: Some(Fix::DownloadMasterlist),
            },
            // A finding with nothing to do gets no line.
            Finding::ListLevel {
                message: "Warning: overlaps could not be checked.".into(),
                items: Vec::new(),
                refuses: false,
                fix: None,
            },
        ];
        let hints = finding_hints("skyrim", &findings);
        assert_eq!(
            hints,
            vec![
                "Run 'agora games instance plugins sort skyrim' to apply them.".to_string(),
                "Run 'agora games instance plugins conflicts skyrim' to see them.".to_string(),
                "Run 'agora games instance plugins masterlist skyrim' to download one.".to_string(),
            ]
        );
    }

    /// A refusal the desktop shows too carries no command inside it.
    #[test]
    fn a_finding_message_names_no_command() {
        use agora_core::game_load_order::{Finding, Fix};
        let conflicts = Finding::ListLevel {
            message: "Info: 2 conflicts between 1 pair of plugins.".into(),
            items: Vec::new(),
            refuses: false,
            fix: Some(Fix::ShowConflicts),
        };
        assert!(
            !conflicts.message().contains("agora "),
            "{}",
            conflicts.message()
        );
    }

    #[test]
    fn an_inactive_master_hint_names_the_plugin_and_the_enable_command() {
        use agora_core::game_load_order::{Finding, MasterProblem};
        let findings = vec![Finding::MasterNotEarlier {
            plugin: "Patch.esp".into(),
            master: "Base.esm".into(),
            problem: MasterProblem::Inactive,
            movable: false,
        }];
        let hint = launch_refusal_hint("skyrim", &findings);
        assert!(hint.contains("plugins enable skyrim Base.esm"), "{hint}");
        assert!(!hint.contains("plugins sort"), "{hint}");
    }

    #[test]
    fn a_late_master_keeps_the_sort_hint() {
        use agora_core::game_load_order::{Finding, MasterProblem};
        let findings = vec![Finding::MasterNotEarlier {
            plugin: "Patch.esp".into(),
            master: "Base.esm".into(),
            problem: MasterProblem::Later,
            movable: true,
        }];
        let hint = launch_refusal_hint("skyrim", &findings);
        assert!(hint.contains("plugins sort skyrim"), "{hint}");
        assert!(!hint.contains("plugins enable"), "{hint}");
    }

    #[test]
    fn a_plugin_filter_says_a_decided_loss_is_the_players_choice() {
        use agora_core::game_load_order::{ConflictPair, OverlapReport};

        let report = OverlapReport {
            decided: 1,
            decided_pairs: vec![ConflictPair {
                winner: "B.esp".into(),
                loser: "A.esp".into(),
                count: 3,
                labels: vec!["GMST fJumpHeightMin".into()],
                new_since_last_launch: false,
            }],
            ..Default::default()
        };
        let lines = overlap_plugin_lines("A.esp", &report);
        assert_eq!(
            lines,
            ["'A.esp' loses 3 changes to 'B.esp' by your choice."]
        );
        assert!(!lines.iter().any(|line| line.contains("neither wins")));
    }

    #[test]
    fn a_patched_pair_reads_as_handled_by_a_patch() {
        use agora_core::game_load_order::OverlapReport;

        let report = OverlapReport {
            patched: 2,
            decided: 1,
            ..Default::default()
        };
        assert_eq!(
            overlap_patch_line(&report).as_deref(),
            Some("2 pairs are handled by a patch; 1 decided by your rules.")
        );
        assert_eq!(overlap_patch_line(&OverlapReport::default()), None);
    }

    #[test]
    fn a_verbose_check_names_each_move_loot_would_make() {
        let lines = sorter_move_lines(&[
            agora_core::game_load_order::SortMove {
                plugin: "B.esp".into(),
                from: 3,
                to: 1,
            },
            agora_core::game_load_order::SortMove {
                plugin: "A.esp".into(),
                from: 1,
                to: 2,
            },
        ]);
        assert_eq!(
            lines,
            [
                "  - 'B.esp' moves from position 3 to 1.",
                "  - 'A.esp' moves from position 1 to 2.",
            ]
        );
    }
}
