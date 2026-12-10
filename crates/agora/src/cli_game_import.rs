//! `agora games import mo2|vortex ...` (MASTER_SPEC §26.10): thin CLI adapter over
//! `agora_core::game_import`.

use std::path::PathBuf;

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum ImportCmd {
    /// Mod Organizer 2: list the setups on this machine, or import one profile as an instance.
    ///
    /// `agora games import mo2 <ModOrganizer.ini> --profile <name>` imports a profile. Every mod
    /// is stored as it is on disk, the profile's load order, plugins, INIs and saves are set on
    /// the new instance, and the setup is only read. `--dry-run` plans without storing anything.
    Mo2 {
        /// Use `scan` to list setups instead of importing one.
        #[command(subcommand)]
        action: Option<Mo2ImportCmd>,
        /// The setup's ModOrganizer.ini.
        ini: Option<PathBuf>,
        /// The profile to import, by folder name.
        #[arg(long)]
        profile: Option<String>,
        /// Import several profiles: `a,b,...` or `all`. Use --as to choose one
        /// instance with a loadout per profile (merged) or one instance per
        /// profile (separate), and --suggest to see Agora's grouping first.
        #[arg(long, value_name = "A,B,...|all")]
        profiles: Option<String>,
        /// How several profiles import: `merged` or `separate`.
        #[arg(long = "as", value_name = "MERGED|SEPARATE")]
        as_mode: Option<ProfileModeArg>,
        /// Print Agora's suggested grouping of the setup's profiles and the
        /// overlap numbers, and stop.
        #[arg(long)]
        suggest: bool,
        /// Name for the new instance. Needed to import the same setup and profile again.
        #[arg(long)]
        name: Option<String>,
        /// Plan the import and print it. Nothing is stored or created.
        #[arg(long)]
        dry_run: bool,
        /// Copy the profile's saves into the instance's own save folder under Documents.
        #[arg(long)]
        copy_saves: bool,
        /// Proceed even if a destination reports too little free space.
        #[arg(long)]
        allow_low_space: bool,
        /// With `--as separate`: also bring in each profile's disabled mods, turned off. By
        /// default each separate instance gets only the mods its profile enables.
        #[arg(long)]
        all_mods: bool,
        /// Import onto this install (an id from `agora games list`) instead of the one at the
        /// setup's gamePath. For a setup whose game folder moved, or a game installed elsewhere.
        #[arg(long, value_name = "INSTALL_ID")]
        install: Option<String>,
    },
    /// Vortex: list the games and profiles its state store holds, or import one profile.
    ///
    /// Vortex must be closed: Agora refuses while Vortex holds the store's lock. Agora reads a
    /// copy of `state.v2`, never the live store, and copies each mod's staging folder as it is on
    /// disk. The layer order comes from `vortex.deployment.json`, with Vortex's rules as the
    /// tie-breaker; a file the two disagree on is reported. Downloads are not copied.
    Vortex {
        /// Use `scan` to list what the store holds instead of importing one profile.
        #[command(subcommand)]
        action: Option<VortexImportCmd>,
        /// The store's folder. Defaults to `%APPDATA%\Vortex\state.v2`.
        #[arg(long, value_name = "DIR")]
        store: Option<PathBuf>,
        /// The game to import, as `scan` lists it: the Vortex game id (`skyrimse`) or the Agora
        /// game id (`skyrim-se`). Required without `scan`.
        #[arg(long)]
        game: Option<String>,
        /// The Vortex profile, by name.
        #[arg(long)]
        profile: Option<String>,
        /// Import several profiles: `a,b,...` or `all`. Use --as to choose one
        /// instance with a loadout per profile (merged) or one instance per
        /// profile (separate), and --suggest to see Agora's grouping first.
        #[arg(long, value_name = "A,B,...|all")]
        profiles: Option<String>,
        /// How several profiles import: `merged` or `separate`.
        #[arg(long = "as", value_name = "MERGED|SEPARATE")]
        as_mode: Option<ProfileModeArg>,
        /// Print Agora's suggested grouping of the game's profiles and the
        /// overlap numbers, and stop.
        #[arg(long)]
        suggest: bool,
        /// Name for the new instance. Needed to import the same profile again.
        #[arg(long)]
        name: Option<String>,
        /// Plan the import and print it. Nothing is stored or created.
        #[arg(long)]
        dry_run: bool,
        /// Import onto this install (an id from `agora games list`) instead of the game folder
        /// Vortex discovered.
        #[arg(long, value_name = "INSTALL_ID")]
        install: Option<String>,
        /// Add Vortex's game folder to Agora first (the `games folder add` path), when it is a
        /// real install Agora does not know yet.
        #[arg(long)]
        add_folder: bool,
        /// Copy the profile's own saves into the instance's own save folder under Documents.
        #[arg(long)]
        copy_saves: bool,
        /// Bring the profile's disabled mods too, turned off. Off by default: the staging folder
        /// is shared by every profile, so the safe default imports only this profile's enabled
        /// mods.
        #[arg(long)]
        all_mods: bool,
        /// List the mods a dry run leaves out, by name, as well as counting them.
        #[arg(long)]
        verbose: bool,
    },
}

/// How `--profiles` imports: one merged instance, or one per profile.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum ProfileModeArg {
    Merged,
    Separate,
}

impl From<ProfileModeArg> for agora_core::game_import::profiles::Grouping {
    fn from(value: ProfileModeArg) -> Self {
        match value {
            ProfileModeArg::Merged => Self::Merged,
            ProfileModeArg::Separate => Self::Separate,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum Mo2ImportCmd {
    /// List Mod Organizer 2 setups on this machine, found in the usual place and by scanning the
    /// fixed drives for ModOrganizer.ini. The mods are not read.
    Scan,
}

/// Vortex: read a copy of its state store (MASTER_SPEC §26.10). Vortex must be closed: the store's
/// lock is refused when it is running.
#[derive(Subcommand)]
pub(crate) enum VortexImportCmd {
    /// List the games and profiles the store holds, whether Agora supports them, and whether the
    /// deployment manifest and plugin list were found. Nothing is written.
    Scan,
}

/// `agora games import mo2 ...` (MASTER_SPEC §26.10): list the Mod Organizer 2 setups on this
/// machine, or plan or run the import of one profile.
pub(crate) fn run_games_import(
    ctx: &agora_core::ctx::CoreContext,
    action: ImportCmd,
    json: bool,
) -> anyhow::Result<()> {
    use agora_core::game_import::{self, ImportPhase, ImportProgress, Mo2Request, RunOptions};
    match action {
        ImportCmd::Mo2 {
            action: Some(Mo2ImportCmd::Scan),
            ..
        } => {
            let report = game_import::scan();
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if report.setups.is_empty() {
                println!("No Mod Organizer 2 setups found.");
            } else {
                for setup in &report.setups {
                    println!("{}", setup.ini_path.display());
                    println!(
                        "  game: {}",
                        setup.game_name.as_deref().unwrap_or("(unknown)")
                    );
                    let profiles = if setup.profiles.is_empty() {
                        "(none)".to_string()
                    } else {
                        setup.profiles.join(", ")
                    };
                    println!("  profiles: {profiles}");
                    let mods = setup
                        .mod_count
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "(unreadable)".to_string());
                    println!("  mods: {mods}");
                    println!("  found by: {}", setup.found_by);
                }
            }
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
        }
        ImportCmd::Mo2 {
            action: None,
            ini: None,
            ..
        } => {
            anyhow::bail!(
                "give the setup's ModOrganizer.ini and --profile, or run `agora games import mo2 scan`"
            );
        }
        ImportCmd::Mo2 {
            action: None,
            ini: Some(ini),
            profile,
            profiles,
            as_mode,
            suggest,
            name,
            dry_run,
            copy_saves,
            allow_low_space,
            all_mods,
            install,
        } => {
            if suggest {
                let sets = game_import::mo2_profile_sets(&ini)?;
                let suggestion = agora_core::game_import::profiles::suggest_grouping(&sets);
                if json {
                    println!("{}", serde_json::to_string_pretty(&suggestion)?);
                } else {
                    print_suggestion(&suggestion);
                }
                return Ok(());
            }
            if let Some(list) = profiles {
                let grouping: agora_core::game_import::profiles::Grouping = as_mode
                    .ok_or_else(|| {
                        anyhow::anyhow!("--as merged|separate is required with --profiles")
                    })?
                    .into();
                let all: Vec<String> = game_import::mo2_profile_sets(&ini)?
                    .into_iter()
                    .map(|profile| profile.name)
                    .collect();
                let chosen = profile_list(&list, &all)?;
                let request = Mo2Request {
                    ini_path: ini,
                    profile: chosen[0].clone(),
                    name,
                    copy_saves,
                    install,
                    all_mods,
                };
                let inventory = agora_core::game_registry::installed_games(ctx);
                let plan =
                    game_import::mo2_plan_profiles(ctx, &inventory, &request, &chosen, grouping)?;
                if dry_run {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&plan)?);
                    } else {
                        print_mo2_multi_plan(&plan);
                    }
                    return Ok(());
                }
                if !json {
                    eprintln!(
                        "Importing {}. Every listed mod is stored as it is on disk; a large setup takes a while.",
                        multigrouping_name(grouping)
                    );
                }
                let report = game_import::mo2_run_profiles(
                    ctx,
                    &inventory,
                    &request,
                    &chosen,
                    grouping,
                    RunOptions {
                        mo2_allow_low_space: allow_low_space,
                        ..RunOptions::default()
                    },
                    &|p: ImportProgress| {
                        if !json && p.phase == ImportPhase::Storing && p.current_mod.is_none() {
                            eprintln!(
                                "  stored {}/{} mods, {} of {}",
                                p.mods_done,
                                p.mods_total,
                                human_gb(p.bytes_done),
                                human_gb(p.bytes_total)
                            );
                        }
                    },
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_mo2_multi_run(&report);
                }
                if report.profiles.iter().any(|p| p.error.is_some()) {
                    let failed = report.profiles.iter().filter(|p| p.error.is_some()).count();
                    anyhow::bail!("{failed} profile(s) failed to import");
                }
                return Ok(());
            }
            let Some(profile) = profile else {
                anyhow::bail!(
                    "--profile is required: name the profile to import, as the setup lists it, or use --profiles"
                );
            };
            let request = Mo2Request {
                ini_path: ini,
                profile,
                name,
                copy_saves,
                install,
                all_mods,
            };
            let inventory = agora_core::game_registry::installed_games(ctx);
            if dry_run {
                let plan = game_import::plan(ctx, &inventory, &request)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                } else {
                    print_mo2_plan(&plan);
                }
                return Ok(());
            }
            if !json {
                eprintln!(
                    "Importing. Every listed mod is stored as it is on disk; a large setup takes a while. If it is interrupted, run it again: stored bytes are reused."
                );
            }
            let report = game_import::run(
                ctx,
                &inventory,
                &request,
                RunOptions {
                    mo2_allow_low_space: allow_low_space,
                    ..RunOptions::default()
                },
                &|p: ImportProgress| {
                    // One line per stored mod: the report that a mod is done carries no mod name.
                    if !json && p.phase == ImportPhase::Storing && p.current_mod.is_none() {
                        eprintln!(
                            "  stored {}/{} mods, {} of {}",
                            p.mods_done,
                            p.mods_total,
                            human_gb(p.bytes_done),
                            human_gb(p.bytes_total)
                        );
                    }
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_mo2_run(&report);
            }
        }
        ImportCmd::Vortex {
            action,
            store,
            game,
            profile,
            profiles,
            as_mode,
            suggest,
            name,
            dry_run,
            install,
            add_folder,
            copy_saves,
            all_mods,
            verbose,
        } => {
            let store = resolve_vortex_store(store)?;
            let inventory = agora_core::game_registry::installed_games(ctx);
            if let Some(VortexImportCmd::Scan) = action {
                let report = agora_core::game_import::vortex::scan(ctx, &inventory, &store)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_vortex_scan(&report);
                }
                return Ok(());
            }
            let Some(game_arg) = game else {
                anyhow::bail!(
                    "--game is required: name the game as `agora games import vortex scan` lists it (its Vortex id or its Agora id)"
                );
            };
            if suggest {
                let sets = agora_core::game_import::vortex::profile_sets(
                    ctx, &inventory, &store, &game_arg,
                )?;
                let suggestion =
                    agora_core::game_import::profiles::suggest_grouping(&sets.profiles);
                if json {
                    println!("{}", serde_json::to_string_pretty(&suggestion)?);
                } else {
                    print_suggestion(&suggestion);
                }
                return Ok(());
            }
            let game = agora_game_api::GameId::new(&game_arg)
                .map_err(|error| anyhow::anyhow!("'{game_arg}' is not a game id: {error}"))?;
            if let Some(list) = profiles {
                let grouping: agora_core::game_import::profiles::Grouping = as_mode
                    .ok_or_else(|| {
                        anyhow::anyhow!("--as merged|separate is required with --profiles")
                    })?
                    .into();
                let all: Vec<String> = agora_core::game_import::vortex::profile_sets(
                    ctx, &inventory, &store, &game_arg,
                )?
                .profiles
                .into_iter()
                .map(|profile| profile.name)
                .collect();
                let chosen = profile_list(&list, &all)?;
                let request = agora_core::game_import::vortex::VortexRequest {
                    store,
                    game,
                    profile: chosen[0].clone(),
                    name,
                    install,
                    add_folder,
                    copy_saves,
                    all_mods,
                };
                let plan = agora_core::game_import::vortex::plan_profiles(
                    ctx, &inventory, &request, &chosen, grouping,
                )?;
                if dry_run {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&plan)?);
                    } else {
                        print_vortex_multi_plan(&plan);
                    }
                    return Ok(());
                }
                if !json {
                    eprintln!(
                        "Importing {}. Every mod is stored as it is in Vortex's staging folder; a large setup takes a while.",
                        multigrouping_name(grouping)
                    );
                }
                let report = agora_core::game_import::vortex::run_profiles(
                    ctx,
                    &inventory,
                    &request,
                    &chosen,
                    grouping,
                    RunOptions::default(),
                    &|p: ImportProgress| {
                        if !json && p.phase == ImportPhase::Storing && p.current_mod.is_none() {
                            eprintln!(
                                "  stored {}/{} mods, {} of {}",
                                p.mods_done,
                                p.mods_total,
                                human_gb(p.bytes_done),
                                human_gb(p.bytes_total)
                            );
                        }
                    },
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_vortex_multi_run(&report);
                }
                if report
                    .profiles
                    .iter()
                    .any(|outcome| outcome.error.is_some())
                {
                    anyhow::bail!("one or more Vortex profiles could not be imported");
                }
                return Ok(());
            }
            let Some(profile) = profile else {
                anyhow::bail!(
                    "--profile is required: name the Vortex profile to import, as `agora games import vortex scan` lists it, or use --profiles"
                );
            };
            let request = agora_core::game_import::vortex::VortexRequest {
                store,
                game,
                profile,
                name,
                install,
                add_folder,
                copy_saves,
                all_mods,
            };
            if dry_run {
                let plan = agora_core::game_import::vortex::plan(ctx, &inventory, &request)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                } else {
                    print_vortex_plan(&plan, verbose);
                }
                return Ok(());
            }
            if !json {
                eprintln!(
                    "Importing. Every mod is stored as it is in Vortex's staging folder; a large setup takes a while. If it is interrupted, run it again: stored bytes are reused."
                );
            }
            let report = agora_core::game_import::vortex::run(
                ctx,
                &inventory,
                &request,
                RunOptions::default(),
                &|p: ImportProgress| {
                    if !json && p.phase == ImportPhase::Storing && p.current_mod.is_none() {
                        eprintln!(
                            "  stored {}/{} mods, {} of {}",
                            p.mods_done,
                            p.mods_total,
                            human_gb(p.bytes_done),
                            human_gb(p.bytes_total)
                        );
                    }
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_vortex_run(&report);
            }
        }
    }
    Ok(())
}

/// The Vortex store to read: the one given, or `%APPDATA%\Vortex\state.v2`. A machine where neither
/// exists is told where we looked, rather than being shown an empty list of games.
fn resolve_vortex_store(store: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(store) = store {
        return Ok(store);
    }
    agora_core::game_import::vortex_store::default_store_path().ok_or_else(|| {
        anyhow::anyhow!(
            "this machine names no user-data folder for Vortex; give the store's folder with --store"
        )
    })
}

fn human_gb(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / 1e9)
}

/// One `--profiles` value: `a,b,...`, or `all` for every profile the setup
/// has. Names are matched case-insensitively and return the setup's spelling.
fn profile_list(arg: &str, all: &[String]) -> anyhow::Result<Vec<String>> {
    if arg.trim().eq_ignore_ascii_case("all") {
        if all.is_empty() {
            anyhow::bail!("this setup has no profiles to import");
        }
        return Ok(all.to_vec());
    }
    let mut names: Vec<String> = Vec::new();
    for wanted in arg.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        let found = all
            .iter()
            .find(|name| name.eq_ignore_ascii_case(wanted))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "'{wanted}' is not one of this setup's profiles: {}",
                    all.join(", ")
                )
            })?;
        if !names.iter().any(|name| name == found) {
            names.push(found.clone());
        }
    }
    if names.is_empty() {
        anyhow::bail!("--profiles needs at least one profile name, or `all`");
    }
    Ok(names)
}

fn print_suggestion(suggestion: &agora_core::game_import::profiles::Suggestion) {
    println!(
        "Agora's grouping (profiles sharing more than {:.0}% of their enabled mods go together):",
        suggestion.threshold * 100.0
    );
    for (index, group) in suggestion.groups.iter().enumerate() {
        println!("  Group {}: {}", index + 1, group.profiles.join(", "));
    }
    for pair in &suggestion.pairs {
        println!(
            "  {} & {}: {} shared of {} enabled ({:.0}%)",
            pair.a,
            pair.b,
            pair.shared,
            pair.union,
            pair.ratio * 100.0
        );
    }
    println!("  {}", suggestion.note);
}

fn multigrouping_name(grouping: agora_core::game_import::profiles::Grouping) -> &'static str {
    use agora_core::game_import::profiles::Grouping;
    match grouping {
        Grouping::Merged => "merged",
        Grouping::Separate => "separate",
    }
}

fn free_space_text(free: Option<u64>) -> String {
    match free {
        Some(bytes) => agora_core::game_tool_swap::human_bytes(bytes),
        None => "unknown".to_string(),
    }
}

fn print_mo2_multi_plan(plan: &agora_core::game_import::Mo2MultiPlan) {
    println!(
        "Import plan: {} profile(s), {}",
        plan.profiles.len(),
        multigrouping_name(plan.grouping)
    );
    println!("  profiles: {}", plan.profiles.join(", "));
    println!(
        "  {} to copy across all destinations, {} free on the content store's drive ({})",
        agora_core::game_tool_swap::human_bytes(plan.bytes),
        free_space_text(plan.free_bytes),
        if plan.fits {
            "it fits"
        } else {
            "it does not fit"
        }
    );
    for (name, profile_plan) in plan.profiles.iter().zip(plan.plans.iter()) {
        println!(
            "  {name}: {} enabled mod(s), {} file(s), {}",
            profile_plan.mods_enabled,
            profile_plan.files,
            agora_core::game_tool_swap::human_bytes(profile_plan.bytes)
        );
    }
    println!("  {}", plan.suggestion.note);
    for warning in &plan.warnings {
        eprintln!("warning: {warning}");
    }
}

fn print_vortex_multi_plan(plan: &agora_core::game_import::vortex::MultiProfilePlan) {
    println!(
        "Import plan: {} profile(s) of {}, {}",
        plan.profiles.len(),
        plan.game_name,
        multigrouping_name(plan.grouping)
    );
    println!("  profiles: {}", plan.profiles.join(", "));
    println!(
        "  brings in {} of content; {} free on the content store's drive ({})",
        agora_core::game_tool_swap::human_bytes(plan.bytes),
        free_space_text(plan.free_bytes),
        if plan.fits {
            "it fits"
        } else {
            "it does not fit"
        }
    );
    for (name, profile_plan) in plan.profiles.iter().zip(plan.plans.iter()) {
        println!(
            "  {name}: {} enabled mod(s), {} file(s), {}",
            profile_plan.mods_enabled,
            profile_plan.files,
            agora_core::game_tool_swap::human_bytes(profile_plan.bytes)
        );
    }
    println!("  {}", plan.suggestion.note);
    for warning in &plan.warnings {
        eprintln!("warning: {warning}");
    }
}

fn print_vortex_multi_run(report: &agora_core::game_import::vortex::MultiProfileReport) {
    print_multi_run(&report.instances, &report.loadouts);
    for outcome in &report.profiles {
        if let Some(instance) = &outcome.instance_id {
            println!("Profile '{}' imported as {instance}.", outcome.profile);
        }
    }
    print_profile_outcomes(&report.profiles);
    for warning in &report.plan.warnings {
        eprintln!("warning: {warning}");
    }
    for save in &report.saves {
        if save.copied > 0 {
            println!(
                "Copied {} save file(s) from profile '{}'.",
                save.copied, save.profile
            );
        }
        if save.skipped_existing > 0 {
            println!(
                "Kept {} save file(s) already in the destination for profile '{}'.",
                save.skipped_existing, save.profile
            );
        }
        if let Some(note) = &save.note {
            println!("Saves for profile '{}': {note}", save.profile);
        }
    }
}

fn print_mo2_multi_run(report: &agora_core::game_import::Mo2MultiReport) {
    print_multi_run(&report.instances, &report.loadouts);
    print_profile_outcomes(&report.profiles);
}

fn print_profile_outcomes(outcomes: &[agora_core::game_import::Mo2ProfileOutcome]) {
    for outcome in outcomes {
        if let Some(error) = &outcome.error {
            eprintln!("Profile '{}' failed: {error}", outcome.profile);
        }
        if let Some(folder) = &outcome.saves_folder {
            if let Some(source) = &outcome.manual_saves_from {
                println!(
                    "To copy saves for '{}' by hand, copy the files in {} into {}.",
                    outcome.profile,
                    source.display(),
                    folder.display()
                );
            } else {
                println!(
                    "Save folder for '{}' is {}.",
                    outcome.profile,
                    folder.display()
                );
            }
        }
        if !outcome.external_files_written.is_empty() {
            println!(
                "Files written outside the instance for profile '{}' ({}):",
                outcome.profile,
                outcome.external_files_written.len()
            );
            for path in &outcome.external_files_written {
                println!("  {}", path.display());
            }
        }
    }
}

fn print_multi_run(instances: &[String], loadouts: &[String]) {
    if instances.len() == 1 {
        println!("Imported one instance: {}", instances[0]);
    } else {
        println!("Imported {} instances:", instances.len());
        for instance in instances {
            println!("  {instance}");
        }
    }
    if !loadouts.is_empty() {
        println!("Loadouts created: {}", loadouts.join(", "));
    }
}

fn mo2_provenance_text(provenance: &agora_core::content_store::Mo2Provenance) -> String {
    use agora_core::content_store::Mo2Provenance;
    match provenance {
        Mo2Provenance::Claimed {
            modid: Some(id), ..
        } => format!("claims Nexus mod {id}, not verified"),
        Mo2Provenance::Claimed { modid: None, .. } => "meta.ini has no mod id".to_string(),
        Mo2Provenance::Absent => "no meta.ini".to_string(),
        Mo2Provenance::Unreadable { reason } => format!("meta.ini unreadable: {reason}"),
    }
}

fn print_mo2_plan(plan: &agora_core::game_import::Mo2Plan) {
    println!(
        "Import plan: profile \"{}\" from {}",
        plan.profile,
        plan.setup.display()
    );
    println!(
        "  game: {} ({}), install {} at {}",
        plan.mo2_game_name,
        plan.game,
        plan.install_id,
        plan.install_location.display()
    );
    if plan.setup_game_path != plan.install_location {
        println!(
            "  the setup's own game folder is {}; importing onto the install above",
            plan.setup_game_path.display()
        );
    }
    println!("  store: {}   instance: {}", plan.store, plan.instance_name);
    println!(
        "  mods: {} enabled, {} disabled, {} files, {}",
        plan.mods_enabled,
        plan.mods_disabled,
        plan.files,
        human_gb(plan.bytes)
    );
    println!(
        "  top-level meta.ini left out of the content: {} (MO2 metadata; its claims are still read as the source)",
        plan.meta_ini_excluded
    );
    println!(
        "  skipped: {} separator(s), {} unmanaged entr(ies)",
        plan.separators,
        plan.unmanaged.len()
    );
    for planned in &plan.mods {
        println!(
            "    line {:>3} {:<8} {} ({} files) [{}]",
            planned.line,
            if planned.enabled {
                "enabled"
            } else {
                "disabled"
            },
            planned.folder,
            planned.files,
            mo2_provenance_text(&planned.provenance)
        );
    }
    if plan.overwrite.present {
        println!(
            "  overwrite: {} files, {}",
            plan.overwrite.files,
            human_gb(plan.overwrite.bytes)
        );
        for generated in &plan.overwrite.generated {
            println!(
                "    {} ({}): {} file(s) become its generated layer, inputs unknown",
                generated.name, generated.tool, generated.files
            );
        }
        println!(
            "    {} file(s) become the \"MO2 overwrite\" layer",
            plan.overwrite.rest_files
        );
    } else {
        println!("  overwrite: none");
    }
    if plan.plugins.kept {
        println!(
            "  plugins: {} active of {} listed, {} locked; {} always-loaded plugin(s) left to the game",
            plan.plugins.active,
            plan.plugins.lines.len(),
            plan.plugins.locked.len(),
            plan.plugins.implicit_skipped.len()
        );
    } else {
        println!("  plugins: the game keeps no plugin list");
    }
    if plan.local_settings {
        let names: Vec<&str> = plan.inis.iter().map(|i| i.name.as_str()).collect();
        println!("  INIs (the profile's own): {}", names.join(", "));
    } else {
        println!("  INIs: the game's own (the profile does not keep its own)");
    }
    if plan.saves.local {
        println!(
            "  saves: the profile's {} file(s), {}; the instance uses its own save folder",
            plan.saves.files,
            human_gb(plan.saves.bytes)
        );
        if !plan.saves.note.is_empty() {
            println!("    {}", plan.saves.note);
        }
    } else {
        println!("  saves: shared with the game");
    }
    for note in &plan.plugins.notes {
        println!("  note: {note}");
    }
    if !plan.problems.is_empty() {
        println!("  problems ({}):", plan.problems.len());
        for problem in &plan.problems {
            match problem.line {
                Some(line) => println!("    line {line}: {}: {}", problem.entry, problem.reason),
                None => println!("    {}: {}", problem.entry, problem.reason),
            }
        }
    }
    for warning in &plan.warnings {
        println!("  warning: {warning}");
    }
    println!("Nothing was stored. Run without --dry-run to import.");
}

fn print_mo2_run(report: &agora_core::game_import::Mo2RunReport) {
    if report.interrupted {
        println!(
            "Stopped after {} mod(s), before the instance was made. Run the import again to finish.",
            report.stored_mods
        );
        return;
    }
    let plan = &report.plan;
    println!(
        "Imported profile \"{}\" as instance {} ({}).",
        plan.profile,
        report.instance_id.as_deref().unwrap_or("?"),
        plan.instance_name
    );
    match (&report.base_id, report.base_built) {
        (Some(base), Some(true)) => println!("  base: {base} (built)"),
        (Some(base), _) => println!("  base: {base} (reused)"),
        _ => {}
    }
    println!(
        "  mods: {} stored; {} content layer(s), {} of them disabled",
        report.stored_mods, report.content_layers, report.disabled_layers
    );
    for duplicate in &report.duplicates {
        println!("  duplicate: {duplicate}");
    }
    for generated in &report.generated_layers {
        println!(
            "  generated layer: {generated} (run `agora games instance tools list` to see it)"
        );
    }
    if let Some(count) = report.plugins_written {
        println!("  plugin list: {count} line(s) written, with MO2's order and locks");
    }
    for finding in &report.plugin_findings {
        println!("  plugin order: {finding}");
    }
    if !report.inis_copied.is_empty() {
        println!("  INIs copied: {}", report.inis_copied.join(", "));
    }
    if report.saves_copied > 0 || report.saves_skipped_existing > 0 {
        println!(
            "  saves copied: {} ({} already there, left alone)",
            report.saves_copied, report.saves_skipped_existing
        );
    }
    if !report.tools_added.is_empty() {
        println!(
            "  tools added from MO2's executables: {}",
            report.tools_added.join(", ")
        );
    }
    for step in &report.next_steps {
        println!("  next: {step}");
    }
    println!("The setup at {} was only read.", plan.setup.display());
}

fn vortex_provenance_text(provenance: &agora_core::content_store::VortexProvenance) -> String {
    use agora_core::content_store::VortexProvenance;
    match provenance {
        VortexProvenance::Claimed {
            modid: Some(id), ..
        } => format!("Nexus mod {id}, not verified"),
        VortexProvenance::Claimed { modid: None, .. } => "no Nexus mod id".to_string(),
        VortexProvenance::Absent => "no source recorded".to_string(),
    }
}

fn print_vortex_scan(report: &agora_core::game_import::vortex::VortexScan) {
    println!("Vortex store: {}", report.store.display());
    if report.games.is_empty() {
        println!("No games in this store.");
    }
    for game in &report.games {
        let title = game
            .game_name
            .as_deref()
            .map(|name| format!(" ({name})"))
            .unwrap_or_default();
        println!(
            "{}: {} - {} mods{}",
            game.vortex_game,
            if game.supported {
                "supported"
            } else {
                "not supported"
            },
            game.mods,
            title
        );
        match (&game.staging, &game.staging_error) {
            (Some(path), _) => println!("  staging: {}", path.display()),
            (None, Some(reason)) => println!("  staging: cannot be read: {reason}"),
            (None, None) => println!("  staging: not named"),
        }
        if let Some(path) = &game.discovered_path {
            println!("  game folder: {}", path.display());
        }
        if let Some(reason) = &game.reason {
            println!("  why not: {reason}");
        }
        if let Some(detection) = &game.detection {
            println!("  detection: {detection}");
        }
        if game.needs_folder_add {
            println!(
                "  add it first with `agora games folder add \"{}\"`, or import with --add-folder",
                game.discovered_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            );
        }
        println!(
            "  deployment manifest: {}",
            if game.manifest_found {
                format!("{} file(s)", game.manifest_files)
            } else {
                let looked: Vec<String> = game
                    .manifest_searched
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                format!("not found (looked in {})", looked.join(", "))
            }
        );
        if let Some(staging) = &game.staging {
            println!(
                "  staging marker: {}",
                if game.staging_marker {
                    "present"
                } else {
                    "__vortex_staging_folder not found"
                }
            );
            let _ = staging;
        }
        if game.profiles.is_empty() {
            println!("  profiles: none");
        }
        for profile in &game.profiles {
            let plugin_note = match (profile.plugins_txt, profile.loadorder_txt) {
                (true, true) => "plugins.txt and loadorder.txt",
                (true, false) => "plugins.txt",
                (false, true) => "loadorder.txt",
                (false, false) => "no plugin list",
            };
            let own = match (profile.local_settings, profile.local_saves) {
                (true, true) => "own INIs and saves",
                (true, false) => "own INIs",
                (false, true) => "own saves",
                (false, false) => "shared settings and saves",
            };
            println!(
                "  profile \"{}\": {} enabled of {} mods, {}, {}",
                profile.name, profile.mods_enabled, profile.mods_total, plugin_note, own
            );
        }
    }
    for warning in &report.warnings {
        println!("  warning: {warning}");
    }
    println!("Nothing was stored.");
}

fn print_vortex_plan(plan: &agora_core::game_import::vortex::VortexPlan, verbose: bool) {
    println!(
        "Import plan: profile \"{}\" from {} (Vortex game {})",
        plan.profile,
        plan.store.display(),
        plan.vortex_game
    );
    println!(
        "  game: {} ({}), install {} at {}",
        plan.game_name,
        plan.game,
        plan.install_id,
        plan.install_location.display()
    );
    println!(
        "  store: {}   instance: {}",
        plan.store_id, plan.instance_name
    );
    println!("  staging folder: {}", plan.staging.display());
    if plan.would_add_folder {
        println!(
            "  the folder would be added first: {}",
            plan.install_location.display()
        );
    }
    println!(
        "  mods: {} enabled, {} disabled, {} files, {}",
        plan.mods_enabled,
        plan.mods_disabled,
        plan.files,
        human_gb(plan.bytes)
    );
    for planned in &plan.mods {
        println!(
            "    {:<8} {} {} ({} files) [{}]",
            if planned.enabled {
                "enabled"
            } else {
                "disabled"
            },
            planned.name,
            planned
                .version
                .as_deref()
                .map(|v| format!("v{v}"))
                .unwrap_or_default(),
            planned.files,
            vortex_provenance_text(&planned.provenance)
        );
    }
    if !plan.mods_left_out.is_empty() {
        println!(
            "  left out: {} disabled mod(s) not enabled in this profile; --all-mods imports them turned off",
            plan.mods_left_out.len()
        );
        if verbose {
            for name in &plan.mods_left_out {
                println!("    {name}");
            }
        }
    }
    println!(
        "  deployment manifest: {} ({} files, {} matched an imported mod)",
        if plan.manifest.found {
            plan.manifest.path.display().to_string()
        } else {
            "not found".to_string()
        },
        plan.manifest.files,
        plan.manifest.matched
    );
    if let Some(reason) = &plan.manifest.damaged {
        println!("    cannot be used: {reason}");
    }
    if !plan.manifest.found {
        let looked: Vec<String> = plan
            .manifest
            .searched
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        println!(
            "    the order comes from Vortex's rules alone; looked in {}",
            looked.join(", ")
        );
    }
    let names: Vec<String> = plan
        .order
        .iter()
        .map(|id| {
            plan.mods
                .iter()
                .find(|m| &m.mod_id == id)
                .map(|m| m.name.clone())
                .unwrap_or_else(|| id.clone())
        })
        .collect();
    println!("  layer order (highest first): {}", names.join(" > "));
    if !plan.disagreements.is_empty() {
        println!(
            "  the manifest and the rules disagree on {} file(s):",
            plan.disagreements.len()
        );
        for disagreement in &plan.disagreements {
            println!(
                "    {}: manifest says {}, the rules alone would pick {}",
                disagreement.file, disagreement.manifest_supplied, disagreement.rules_supply
            );
        }
    }
    if plan.plugins.kept {
        println!(
            "  plugins: {} active of {} listed; {} always-loaded plugin(s) left to the game",
            plan.plugins.active,
            plan.plugins.lines.len(),
            plan.plugins.implicit_skipped.len()
        );
    } else {
        println!("  plugins: the game keeps no plugin list");
    }
    for note in &plan.plugins.notes {
        println!("  note: {note}");
    }
    if let Some(path) = &plan.userlist.path {
        println!(
            "  userlist: {} ({} load-after rule(s))",
            path.display(),
            plan.userlist.rules.len()
        );
        for rule in &plan.userlist.rules {
            println!("    {} loads after {}", rule.item, rule.after);
        }
        for rule in &plan.userlist.refused {
            println!(
                "    refused: {} after {}: {}",
                rule.item, rule.after, rule.reason
            );
        }
        for line in &plan.userlist.not_imported {
            println!("    not imported: {line}");
        }
    }
    if plan.local_settings {
        let names: Vec<&str> = plan.inis.iter().map(|ini| ini.name.as_str()).collect();
        println!(
            "  INIs (the profile's own): {}",
            if names.is_empty() {
                "none found in its folder".to_string()
            } else {
                names.join(", ")
            }
        );
    } else {
        println!("  INIs: shared with the game");
    }
    if plan.local_saves {
        println!(
            "  saves (the profile's own): {} file(s), {}; copied only with --copy-saves",
            plan.saves.files,
            human_gb(plan.saves.bytes)
        );
        if !plan.saves.note.is_empty() {
            println!("    {}", plan.saves.note);
        }
    } else {
        println!("  saves: shared with the game");
    }
    for problem in &plan.problems {
        println!("  problem: {}: {}", problem.entry, problem.reason);
    }
    for warning in &plan.warnings {
        println!("  warning: {warning}");
    }
    println!("Nothing was stored. Run without --dry-run to import.");
}

fn print_vortex_run(report: &agora_core::game_import::vortex::VortexRunReport) {
    if report.interrupted {
        println!(
            "Stopped after {} mod(s), before the instance was made. Run the import again to finish.",
            report.stored_mods
        );
        return;
    }
    let plan = &report.plan;
    println!(
        "Imported profile \"{}\" as instance {} ({}).",
        plan.profile,
        report.instance_id.as_deref().unwrap_or("?"),
        plan.instance_name
    );
    match (&report.base_id, report.base_built) {
        (Some(base), Some(true)) => println!("  base: {base} (built)"),
        (Some(base), _) => println!("  base: {base} (reused)"),
        _ => {}
    }
    println!(
        "  mods: {} stored; {} content layer(s), {} of them disabled",
        report.stored_mods, report.content_layers, report.disabled_layers
    );
    for duplicate in &report.duplicates {
        println!("  duplicate: {duplicate}");
    }
    if let Some(count) = report.plugins_written {
        println!("  plugin list: {count} line(s) written");
    }
    for finding in &report.plugin_findings {
        println!("  plugin order: {finding}");
    }
    if report.rules_added > 0 {
        println!("  load-after rules added: {}", report.rules_added);
    }
    for refused in &report.rules_refused {
        println!("  load-after rule refused: {refused}");
    }
    if !report.inis_copied.is_empty() {
        println!("  INIs copied: {}", report.inis_copied.join(", "));
    }
    if report.saves_copied > 0 || report.saves_skipped_existing > 0 {
        println!(
            "  saves copied: {} ({} already there, left alone)",
            report.saves_copied, report.saves_skipped_existing
        );
    }
    for path in &report.external_files_written {
        println!("  save written outside the instance: {}", path.display());
    }
    for step in &report.next_steps {
        println!("  next: {step}");
    }
    println!(
        "The Vortex store at {} was only read.",
        plan.store.display()
    );
}
