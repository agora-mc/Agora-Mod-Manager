//! `agora crash analyze`: diagnose crash files, with an instance behind them or on their own.
//!
//! A thin adapter over [`agora_core::crash_engine::analyze`]. It reads the files, loads the crash
//! packs of installed plugins plus any `--plugin-dir` development folder, starts the script host a
//! script parser or inspector needs, and prints the answer. With `--instance` it also reads that
//! instance's deployed view so refs attribute to mods and an inspector can open one file; it
//! changes no game file, only Agora's own metadata caches.

use agora_core::crash_engine::attribution::Resolver;
use agora_core::crash_engine::history::{summarize, CrashHistory, HistoryOwner};
use agora_core::crash_engine::{
    analyze, analyze_with_history, owner_name, AnalyzeInput, AnalyzeOutput, CrashFile,
    InstanceAnalysis, InstanceInspector,
};
use agora_core::crash_history::{self, HistorySetup, LogSweepLimits, PreparedHistory};
use agora_core::crash_packs::{load_plugin_packs, LoadedCrashPack};
use agora_core::game_script::instance_reads;
use agora_game_api::crash::{
    CodeEntry, CouldNotCheck, CouldNotCheckReason, GameHandle, LocalText, MatchedBy, RefMap,
    RoleRule, SaveRiskLabel, SessionVerdict,
};
use agora_plugin_api::host::{ActivationRequest, GameReads, ScriptHost};
use agora_plugin_api::manifest::PluginId;
use agora_plugin_host::QuickJsHost;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Subcommand;

use crate::{cli_content_parity, OutputFormat};

#[derive(Subcommand)]
pub(crate) enum CrashCmd {
    /// List crash reports for an instance.
    List { instance: String },
    /// Read the content of a crash report file.
    Inspect { instance: String, file: String },
    /// Print the newest stored crash answer for an instance.
    Last { instance: String },
    /// Print a stored crash answer by session id.
    Show { session: String },
    /// Print the pattern across this instance's crash logs and stored crash answers.
    Patterns { instance: String },
    /// Collect recent logs and run the full local crash investigation.
    Investigate {
        instance: String,
        /// Add an explicit diagnostic text file. May be repeated.
        #[arg(long = "file")]
        files: Vec<PathBuf>,
        /// Search from an RFC 3339 time, or this long before now (for example `90m`, `2h`, `1d`).
        /// Without it, the newest session's window is used, or the last hour.
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
    },
    /// Diagnose crash files against an instance, or on their own when none is named.
    Analyze {
        /// The crash file to read. May be repeated. Not needed with --paste.
        #[arg(required_unless_present = "paste")]
        files: Vec<PathBuf>,
        /// Read the crash text from stdin as a pasted fragment. The crash rules' snippet parsers
        /// may read it, and the answer says the text was a snippet.
        #[arg(long)]
        paste: bool,
        /// Analyze each file as its own crash, then summarize the pattern across them.
        #[arg(long)]
        each: bool,
        /// The instance the crash came from. Lets an inspector open a file in its deployed view.
        #[arg(long = "instance")]
        instance: Option<String>,
        /// A plugin development folder to read crash rules from. May be repeated.
        #[arg(long = "plugin-dir")]
        plugin_dirs: Vec<PathBuf>,
        /// The game version the crash came from, when you know it.
        #[arg(long = "game-version")]
        game_version: Option<String>,
        /// Run a script parser from a --plugin-dir folder. Without it, such a folder is refused.
        #[arg(long = "allow-code")]
        allow_code: bool,
        /// With --json, also print what each parser found. For writing and checking rules.
        #[arg(long, requires = "json")]
        facts: bool,
    },
    #[command(flatten)]
    Parity(crate::cli_content_parity::CrashParityCmd),
}

/// The packs and script host a live session analysis runs with, loaded the same way `crash
/// analyze` loads them: every installed plugin's packs, the packs compiled into Agora, and the
/// script host activated for any that need one.
pub struct LivePacks {
    pub packs: Vec<LoadedCrashPack>,
    pub built_in: Vec<agora_game_api::crash::BuiltInPack>,
    pub host: Arc<dyn ScriptHost>,
}

pub fn load_live_packs(ctx: &agora_core::ctx::Ctx) -> anyhow::Result<LivePacks> {
    let host: Arc<dyn ScriptHost> = Arc::new(QuickJsHost::new());
    let installed = agora_core::crash_live::load_installed_packs(ctx, host.clone())?;
    for problem in &installed.problems {
        eprintln!("Warning: {problem}");
    }
    // The built-in packs are linter-checked by the live path itself, so they are passed raw.
    let built_in = agora_game_minecraft::crash::built_in_packs();
    Ok(LivePacks {
        packs: installed.packs,
        built_in,
        host,
    })
}

/// Collect the instance's recent evidence and diagnose it with the same engine `crash analyze`
/// uses. The search is core's one evidence search, the same one the live diagnosis runs, so it
/// follows the crash packs' sources for any game instead of only Minecraft's folders.
pub async fn investigate(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
    explicit: &[PathBuf],
    since: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let live = load_live_packs(ctx)?;
    let instances = agora_game_minecraft::installed_content::MinecraftInstanceProvider;
    let window = investigation_window(ctx, instance_id, since)?;
    let session = agora_core::crash_engine::evidence::CrashSession {
        session_id: format!("investigate-{instance_id}"),
        pid: None,
        working_dir: None,
        window,
    };
    let evidence = agora_core::crash_live::collect_instance_evidence(
        ctx,
        instance_id,
        &agora_core::crash_live::LivePacks {
            packs: &live.packs,
            built_in: &live.built_in,
            host: live.host.as_ref(),
            instances: Some(&instances),
        },
        &session,
        explicit,
    )
    .map_err(|error| anyhow::anyhow!("Could not read instance '{instance_id}': {error}"))?;
    if evidence.game_packs().next().is_none() {
        anyhow::bail!(
            "No crash rules apply to the game '{}', so Agora cannot tell which folders to search. Install the game's plugin, or name a file with --file.",
            evidence.resolved.game_id
        );
    }
    let files = evidence.files();
    if files.is_empty() {
        anyhow::bail!("{}", no_evidence_reason(instance_id, &evidence));
    }
    if !json {
        for line in evidence.lines() {
            let role = if line.primary {
                "primary"
            } else {
                "supporting"
            };
            println!("Evidence: {} ({role})", line.basename);
        }
    }

    let game_packs: Vec<&LoadedCrashPack> = evidence.game_packs().collect();
    let ref_maps: Vec<agora_game_api::crash::RefMap> = game_packs
        .iter()
        .flat_map(|pack| pack.pack.ref_maps.iter().cloned())
        .collect();
    let roles: Vec<agora_game_api::crash::RoleRule> = game_packs
        .iter()
        .flat_map(|pack| pack.pack.roles.iter().cloned())
        .collect();
    let resolved = &evidence.resolved;
    let resolver = Resolver::new(resolved.view.clone(), ref_maps, roles);
    let scope = Arc::new(
        agora_core::game_script::instance_reads(ctx, instance_id)
            .map_err(|error| anyhow::anyhow!("Could not read instance '{instance_id}': {error}"))?,
    );
    let inspector = InstanceInspector::new(
        live.host.as_ref(),
        &evidence.packs,
        &resolver,
        scope,
        GameHandle {
            id: resolved.game_id.clone(),
            runtime_version: resolved.runtime_version.clone(),
        },
    );
    let instance = InstanceAnalysis {
        game_id: &resolved.game_id,
        resolver: &resolver,
        inspector: &inspector,
        could_not_check: &resolved.could_not_check,
    };
    let output = analyze(&AnalyzeInput {
        packs: &evidence.packs,
        files: &files,
        runtime_version: resolved.runtime_version.as_deref(),
        host: live.host.as_ref(),
        built_in: &live.built_in,
        instance: Some(instance),
    })?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "answer": output.answer,
                "files": output.files,
            }))?
        );
    } else {
        print_text(&output);
    }
    if !output.read_any() {
        anyhow::bail!("No crash file could be read.");
    }
    Ok(())
}

/// The window `crash investigate` searches with. Without `--since` this is core's choice (the
/// newest session's span, or the last hour); with it, the caller's start and now.
fn investigation_window(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
    since: Option<&str>,
) -> anyhow::Result<agora_core::crash_engine::evidence::SessionWindow> {
    let Some(text) = since else {
        return Ok(agora_core::crash_live::investigation_window(
            ctx,
            instance_id,
        ));
    };
    let now = ctx.clock.now();
    let started = if let Ok(time) = chrono::DateTime::parse_from_rfc3339(text) {
        time.with_timezone(&chrono::Utc).into()
    } else if let Ok(date) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let Some(midnight) = date.and_hms_opt(0, 0, 0) else {
            anyhow::bail!("--since '{text}' is not a duration or an RFC 3339 time");
        };
        midnight.and_utc().into()
    } else if let Some(elapsed) = parse_duration(text) {
        now.checked_sub(elapsed)
            .ok_or_else(|| anyhow::anyhow!("--since '{text}' is too far in the past"))?
    } else {
        anyhow::bail!("--since '{text}' is not a duration or an RFC 3339 time");
    };
    if started > now {
        anyhow::bail!("--since '{text}' is in the future, so there is nothing to search yet.");
    }
    Ok(agora_core::crash_engine::evidence::SessionWindow::new(
        started, now,
    ))
}

fn parse_duration(text: &str) -> Option<std::time::Duration> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut seconds: u64 = 0;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 {
            return None;
        }
        let amount: u64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit = rest.chars().next()?;
        let multiplier = match unit {
            's' => 1,
            'm' => 60,
            'h' => 60 * 60,
            'd' => 24 * 60 * 60,
            _ => return None,
        };
        seconds = seconds.checked_add(amount.checked_mul(multiplier)?)?;
        rest = &rest[unit.len_utf8()..];
    }
    Some(std::time::Duration::from_secs(seconds))
}

/// Why the search found nothing, in the terms the brief asks for: a folder that could not be
/// looked at is "could not check" and names its plugin, never a clean "nothing found".
fn no_evidence_reason(
    instance_id: &str,
    evidence: &agora_core::crash_live::InstanceEvidence,
) -> String {
    let mut why = format!("No crash evidence found for '{instance_id}'.");
    let unreadable: Vec<_> = evidence
        .collection
        .folders
        .iter()
        .filter(|folder| {
            matches!(
                folder.state,
                agora_core::crash_engine::evidence::FolderState::Unreadable
            )
        })
        .collect();
    if !evidence.collection.problems.is_empty() || !unreadable.is_empty() {
        why.push_str(" Could not check:");
        for problem in &evidence.collection.problems {
            why.push_str(&format!(
                "
  - {} (from {}): {}",
                problem.source_id, problem.plugin_id, problem.detail
            ));
        }
        for folder in unreadable {
            let detail = folder
                .detail
                .as_deref()
                .unwrap_or("the folder could not be read");
            why.push_str(&format!(
                "
  - {} (from {}): {detail}",
                folder.source_id, folder.plugin_id
            ));
        }
    } else if evidence.collection.folders.is_empty() {
        why.push_str(" No crash rule named a folder to search.");
    } else {
        why.push_str(" Every folder the game's crash rules name was missing or empty.");
    }
    why
}

pub struct AnalyzeArgs {
    pub files: Vec<PathBuf>,
    /// Read text from stdin as a pasted fragment, so a pack's `snippet` parsers may read it.
    pub paste: bool,
    /// Analyze each file as its own crash, then summarize the pattern across them.
    pub each: bool,
    pub instance: Option<String>,
    pub plugin_dirs: Vec<PathBuf>,
    pub game_version: Option<String>,
    pub allow_code: bool,
    /// Add what each parser found to the JSON output.
    pub facts: bool,
    pub json: bool,
}

pub async fn run(ctx: &agora_core::ctx::Ctx, args: AnalyzeArgs) -> anyhow::Result<()> {
    let host: Arc<dyn ScriptHost> = Arc::new(QuickJsHost::new());
    // The one shared loader adds the signed catalog's community signatures and activates every
    // script pack, so `agora crash analyze` reads exactly what a live diagnosis reads.
    let installed = agora_core::crash_live::load_installed_packs(ctx, host.clone())?;
    for problem in &installed.problems {
        eprintln!("Warning: {problem}");
    }
    let mut packs: Vec<LoadedCrashPack> = installed.packs;
    // The packs compiled into Agora load through the same linter as a plugin's.
    let built_in = agora_game_minecraft::crash::built_in_packs();
    let built_in_report = agora_core::crash_packs::load_built_in_packs(&built_in);
    for problem in &built_in_report.problems {
        eprintln!("Warning: {problem}");
    }
    packs.extend(built_in_report.packs);

    for folder in &args.plugin_dirs {
        let (folder_packs, script_ids) = load_development_folder(folder)?;
        if !script_ids.is_empty() && !args.allow_code {
            anyhow::bail!(
                "{} has a crash parser or inspector written in a script, which runs code. Pass --allow-code to run it.",
                folder.display()
            );
        }
        packs.extend(folder_packs);
        for id in script_ids {
            activate_folder_parser(&host, ctx, folder, &id)?;
        }
    }

    if packs.is_empty() {
        anyhow::bail!("No crash rules loaded, so Agora cannot read crash files.");
    }

    let mut crash_files = Vec::with_capacity(args.files.len() + usize::from(args.paste));
    for path in &args.files {
        let bytes = std::fs::read(path)
            .map_err(|error| anyhow::anyhow!("Could not read {}: {error}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("crash file")
            .to_string();
        // A file the user named on the command line is a whole file, never a pasted fragment.
        crash_files.push(CrashFile::new(name, bytes));
    }
    if args.paste {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|error| anyhow::anyhow!("Could not read the pasted text: {error}"))?;
        // Only this origin may fall back to a snippet parser.
        crash_files.push(CrashFile::pasted("pasted text", bytes));
    }

    // With an instance the game is known, so only its packs take part, refs resolve to the mods
    // that provide them, and an inspector may open one file in the deployed view. Without one the
    // loose-file path is unchanged: names stand for themselves and nothing is inspected.
    let mut instance_game_id: Option<String> = None;
    let mut instance_resolver: Option<Resolver> = None;
    let mut instance_scope: Option<Arc<dyn GameReads>> = None;
    let mut instance_notes: Vec<CouldNotCheck> = Vec::new();
    let mut effective_version = args.game_version.clone();
    if let Some(instance_id) = args.instance.as_deref() {
        let resolved = resolve_instance(ctx, instance_id)?;
        let game_id = resolved.game_id.clone();
        // Only the instance's game and the packs for every game may say how a ref is attributed.
        let game_packs: Vec<&LoadedCrashPack> = packs
            .iter()
            .filter(|pack| {
                pack.pack.games.is_empty() || pack.pack.games.iter().any(|game| game == &game_id)
            })
            .collect();
        let ref_maps: Vec<RefMap> = game_packs
            .iter()
            .flat_map(|pack| pack.pack.ref_maps.iter().cloned())
            .collect();
        let roles: Vec<RoleRule> = game_packs
            .iter()
            .flat_map(|pack| pack.pack.roles.iter().cloned())
            .collect();
        instance_resolver = Some(Resolver::new(resolved.view, ref_maps, roles));
        instance_scope = Some(Arc::new(instance_reads(ctx, instance_id).map_err(
            |error| anyhow::anyhow!("Could not read instance '{instance_id}': {error}"),
        )?));
        if effective_version.is_none() {
            effective_version = resolved.runtime_version;
        }
        instance_notes = resolved.could_not_check;
        instance_game_id = Some(game_id);
    }
    let instance_inspector = match (&instance_resolver, &instance_scope) {
        (Some(resolver), Some(scope)) => Some(InstanceInspector::new(
            host.as_ref(),
            &packs,
            resolver,
            scope.clone(),
            GameHandle {
                id: instance_game_id.clone().unwrap_or_default(),
                runtime_version: effective_version.clone(),
            },
        )),
        _ => None,
    };
    let instance = match (
        instance_game_id.as_deref(),
        instance_resolver.as_ref(),
        instance_inspector.as_ref(),
    ) {
        (Some(game_id), Some(resolver), Some(inspector)) => Some(InstanceAnalysis {
            game_id,
            resolver,
            inspector,
            could_not_check: &instance_notes,
        }),
        _ => None,
    };

    // With an instance, the same packs' sources also name older crash logs. Sweep them, then feed
    // the pattern across those crashes into this analysis. A history failure is stated, never read
    // as "no earlier crashes".
    let limits = LogSweepLimits::default();
    let (prepared, history_error): (Option<PreparedHistory>, Option<String>) = match (
        args.instance.as_deref(),
        instance_game_id.as_deref(),
        instance_resolver.as_ref(),
        instance_inspector.as_ref(),
    ) {
        (Some(instance_id), Some(game_id), Some(resolver), Some(inspector)) => {
            let conn = ctx.db()?;
            let exclude_hashes: Vec<String> = crash_files
                .iter()
                .map(|file| crash_history::content_hash(&file.bytes))
                .collect();
            let latest = agora_core::session_ledger::list(&conn, instance_id, 1)
                .ok()
                .and_then(|mut sessions| sessions.pop());
            let setup_pair = latest.as_ref().and_then(|session| {
                session
                    .manifest
                    .as_ref()
                    .map(|manifest| (manifest.hash(), session.started_at.clone()))
            });
            match crash_history::prepare(
                ctx,
                &conn,
                HistorySetup {
                    instance_id,
                    game_id,
                    runtime_version: effective_version.as_deref(),
                    packs: &packs,
                    built_in: &built_in,
                    host: host.as_ref(),
                    resolver,
                    inspector,
                    could_not_check: &instance_notes,
                    setup: setup_pair
                        .as_ref()
                        .map(|(hash, started)| (hash.as_str(), started.as_str())),
                    exclude_hashes: &exclude_hashes,
                    exclude_session_id: None,
                },
                limits,
                true,
            ) {
                Ok(prepared) => (Some(prepared), None),
                Err(why) => {
                    eprintln!("Warning: the crash history was not read: {why}");
                    (None, Some(why))
                }
            }
        }
        _ => (None, None),
    };

    if args.each {
        let history_input = prepared.as_ref().map(|prepared| prepared.input(&[]));
        let mut outputs = Vec::with_capacity(crash_files.len());
        for file in &crash_files {
            outputs.push(analyze_with_history(
                &AnalyzeInput {
                    packs: &packs,
                    files: std::slice::from_ref(file),
                    runtime_version: effective_version.as_deref(),
                    host: host.as_ref(),
                    built_in: &built_in,
                    instance,
                },
                &[],
                &[],
                SessionVerdict::Crashed {
                    how: MatchedBy::Supplied,
                },
                history_input.as_ref(),
            )?);
        }
        add_history_notes(
            &mut outputs,
            prepared.as_ref(),
            history_error.as_deref(),
            limits,
        );
        if args.json {
            let crashes: Vec<serde_json::Value> = outputs
                .iter()
                .map(|output| {
                    let mut value = serde_json::json!({
                        "file": output.record.artifact,
                        "answer": output.answer,
                        "files": output.files,
                    });
                    if args.facts {
                        value["parsed"] = parsed_json(output);
                    }
                    value
                })
                .collect();
            let records: Vec<_> = outputs.iter().map(|output| output.record.clone()).collect();
            let summary = summarize(&records);
            let mut value = serde_json::json!({
                "crashes": crashes,
                "summary": summary,
            });
            if let Some(prepared) = &prepared {
                value["stored_history"] = serde_json::to_value(prepared.summary())?;
                value["sweep"] = serde_json::to_value(&prepared.sweep)?;
            }
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            print_each_text(&outputs);
        }
        if !outputs.iter().any(|output| output.read_any()) {
            anyhow::bail!("No crash file could be read.");
        }
        return Ok(());
    }

    let history_input = prepared.as_ref().map(|prepared| prepared.input(&[]));
    let mut output = analyze_with_history(
        &AnalyzeInput {
            packs: &packs,
            files: &crash_files,
            runtime_version: effective_version.as_deref(),
            host: host.as_ref(),
            built_in: &built_in,
            instance,
        },
        &[],
        &[],
        SessionVerdict::Crashed {
            how: MatchedBy::Supplied,
        },
        history_input.as_ref(),
    )?;
    add_history_notes(
        std::slice::from_mut(&mut output),
        prepared.as_ref(),
        history_error.as_deref(),
        limits,
    );

    if args.json {
        let mut value = serde_json::json!({
            "answer": output.answer,
            "files": output.files,
        });
        if args.facts {
            value["parsed"] = parsed_json(&output);
        }
        if let Some(prepared) = &prepared {
            value["stored_history"] = serde_json::to_value(prepared.summary())?;
            value["sweep"] = serde_json::to_value(&prepared.sweep)?;
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print_text(&output);
        if let Some(prepared) = &prepared {
            if !prepared.prior.is_empty() {
                println!();
                println!("Stored crash history:");
                print_history(&prepared.summary());
            }
        }
    }

    if !output.read_any() {
        anyhow::bail!("No crash file could be read.");
    }
    Ok(())
}

/// Add the sweep's limitations to each answer, so a log it did not reach is "not checked", never
/// silently treated as absent. A log left out on purpose is a note for the pack author: the JSON
/// answer keeps it, the player answer's filter drops it.
fn add_history_notes(
    outputs: &mut [AnalyzeOutput],
    prepared: Option<&PreparedHistory>,
    history_error: Option<&str>,
    limits: LogSweepLimits,
) {
    let Some(prepared) = prepared else {
        if let Some(why) = history_error {
            let note = older_crash_note(
                CouldNotCheckReason::NotRetained,
                format!("the older crash logs could not be read: {why}"),
            );
            for output in outputs.iter_mut() {
                output.answer.could_not_check.push(note.clone());
            }
        }
        return;
    };
    let mut notes = Vec::new();
    if let Some(text) = prepared.skipped_note(limits) {
        notes.push(older_crash_note(CouldNotCheckReason::NotRetained, text));
    }
    if let Some(sweep) = &prepared.sweep {
        for skipped in &sweep.skipped {
            notes.push(skipped_log_note(skipped));
        }
        for problem in &sweep.problems {
            notes.push(older_crash_note(
                CouldNotCheckReason::NotRetained,
                format!(
                    "an older crash source ({}) could not be checked: {}",
                    problem.source_id, problem.detail
                ),
            ));
        }
    }
    for note in notes {
        for output in outputs.iter_mut() {
            output.answer.could_not_check.push(note.clone());
        }
    }
}

fn older_crash_note(reason: CouldNotCheckReason, detail: String) -> CouldNotCheck {
    CouldNotCheck {
        reason,
        subject: "older crash logs".to_string(),
        detail: Some(detail),
        source: None,
    }
}

/// A log the sweep left alone: a limitation a player may need to know about, or a file it skipped
/// on purpose (this crash, or one already diagnosed) and only a pack author cares about.
fn skipped_log_note(skipped: &crash_history::SkippedLog) -> CouldNotCheck {
    older_crash_note(
        if skipped.intentional {
            CouldNotCheckReason::SkippedOnPurpose
        } else {
            CouldNotCheckReason::NotRetained
        },
        format!(
            "{} was not checked as an older crash log: {}.",
            skipped.name, skipped.reason
        ),
    )
}

/// `agora crash patterns <instance>`: print the pattern across the crashes Agora already knows.
/// An instance with nothing stored is swept first, so this both fills and reads the cache. A
/// sweep that fails is an error, never an empty pattern.
pub fn run_patterns(ctx: &agora_core::ctx::Ctx, instance: &str, json: bool) -> anyhow::Result<()> {
    let live = load_live_packs(ctx)?;
    let mut packs = live.packs;
    let built_in_report = agora_core::crash_packs::load_built_in_packs(&live.built_in);
    for problem in &built_in_report.problems {
        eprintln!("Warning: {problem}");
    }
    packs.extend(built_in_report.packs);

    let resolved = resolve_instance(ctx, instance)?;
    let game_id = resolved.game_id.clone();
    let runtime_version = resolved.runtime_version.clone();
    let notes = resolved.could_not_check.clone();
    let game_packs: Vec<&LoadedCrashPack> = packs
        .iter()
        .filter(|pack| {
            pack.pack.games.is_empty() || pack.pack.games.iter().any(|game| game == &game_id)
        })
        .collect();
    let ref_maps: Vec<RefMap> = game_packs
        .iter()
        .flat_map(|pack| pack.pack.ref_maps.iter().cloned())
        .collect();
    let roles: Vec<RoleRule> = game_packs
        .iter()
        .flat_map(|pack| pack.pack.roles.iter().cloned())
        .collect();
    let resolver = Resolver::new(resolved.view, ref_maps, roles);
    let scope = Arc::new(
        instance_reads(ctx, instance)
            .map_err(|error| anyhow::anyhow!("Could not read instance '{instance}': {error}"))?,
    );
    let inspector = InstanceInspector::new(
        live.host.as_ref(),
        &packs,
        &resolver,
        scope,
        GameHandle {
            id: game_id.clone(),
            runtime_version: runtime_version.clone(),
        },
    );

    let conn = ctx.db()?;
    let stored = crash_history::stored_log_count(&conn, instance)?;
    let latest = agora_core::session_ledger::list(&conn, instance, 1)
        .ok()
        .and_then(|mut sessions| sessions.pop());
    let setup_pair = latest.as_ref().and_then(|session| {
        session
            .manifest
            .as_ref()
            .map(|manifest| (manifest.hash(), session.started_at.clone()))
    });
    let limits = LogSweepLimits::default();
    let prepared = crash_history::prepare(
        ctx,
        &conn,
        HistorySetup {
            instance_id: instance,
            game_id: &game_id,
            runtime_version: runtime_version.as_deref(),
            packs: &packs,
            built_in: &live.built_in,
            host: live.host.as_ref(),
            resolver: &resolver,
            inspector: &inspector,
            could_not_check: &notes,
            setup: setup_pair
                .as_ref()
                .map(|(hash, started)| (hash.as_str(), started.as_str())),
            exclude_hashes: &[],
            exclude_session_id: None,
        },
        limits,
        stored == 0,
    )
    .map_err(|error| anyhow::anyhow!("The crash history could not be read: {error}"))?;

    let summary = prepared.summary();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "instance": instance,
                "stored_logs": stored,
                "sweep": prepared.sweep,
                "summary": summary,
            }))?
        );
        return Ok(());
    }
    if let Some(sweep) = &prepared.sweep {
        print_sweep(sweep);
    }
    if prepared.prior.is_empty() {
        println!(
            "No crash logs or stored session answers were found for instance '{instance}'.              Nothing was checked, so this is not a clean result."
        );
        return Ok(());
    }
    print_history(&summary);
    Ok(())
}

fn print_sweep(sweep: &crash_history::LogSweepReport) {
    println!(
        "Swept {} source(s): {} log(s) found, {} newly analysed, {} already stored.",
        sweep.sources, sweep.found, sweep.analyzed, sweep.reused
    );
    if sweep.skipped_older > 0 {
        println!(
            "Left {} older log(s) for a later sweep.",
            sweep.skipped_older
        );
    }
    if !sweep.problems.is_empty() {
        println!("Could not check:");
        for problem in &sweep.problems {
            println!("  - {}: {}", problem.source_id, problem.detail);
        }
    }
}

/// The view behind `--instance`, through the one router the live path uses too. Core reads a
/// generic game instance; the Minecraft package supplies the branch for its own instance system,
/// so no game's names or file layout reach this adapter or core.
fn resolve_instance(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
) -> anyhow::Result<agora_core::crash_engine::instance_view::ResolvedCrashInstance> {
    Ok(
        agora_core::crash_engine::instance_view::resolve_crash_instance(
            ctx,
            instance_id,
            Some(&MinecraftInstances),
        )?,
    )
}

/// The Minecraft instance system, supplied to the shared router from this adapter. Core cannot
/// name a game, so this small branch lives where the game package is already known.
struct MinecraftInstances;

impl agora_core::crash_engine::instance_view::ExtraInstanceProvider for MinecraftInstances {
    fn resolve(
        &self,
        ctx: &agora_core::ctx::Ctx,
        instance_id: &str,
    ) -> agora_core::error::LauncherResult<
        Option<agora_core::crash_engine::instance_view::ResolvedCrashInstance>,
    > {
        Ok(
            agora_game_minecraft::installed_content::crash_instance_view(ctx, instance_id)?.map(
                |found| agora_core::crash_engine::instance_view::ResolvedCrashInstance {
                    game_id: found.game_id,
                    runtime_version: found.runtime_version,
                    view: found.view,
                    could_not_check: found.could_not_check,
                },
            ),
        )
    }
}

/// What each parser found, for `--json --facts`.
fn parsed_json(output: &AnalyzeOutput) -> serde_json::Value {
    serde_json::Value::Array(
        output
            .parsed
            .iter()
            .map(|parsed| {
                serde_json::json!({
                    "file": parsed.artifact,
                    "plugin_id": parsed.plugin.id,
                    "parser_id": parsed.parser_id,
                    "output": parsed.output,
                })
            })
            .collect(),
    )
}

/// Read one development folder the way `agora plugin validate` does, and name the plugin ids that
/// contribute script code so the caller can decide about running it.
fn load_development_folder(folder: &Path) -> anyhow::Result<(Vec<LoadedCrashPack>, Vec<String>)> {
    let manifest = agora_core::plugins::install::read_folder_manifest(folder)?;
    let report = load_plugin_packs(manifest.id.as_str(), folder, &manifest);
    for problem in &report.problems {
        eprintln!("Warning: {problem}");
    }
    let script_ids = report
        .packs
        .iter()
        .filter(|pack| has_script_code(pack))
        .map(|pack| pack.plugin_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok((report.packs, script_ids))
}

/// Plugin ids whose packs contain script code, deduplicated in a stable order.
fn has_script_code(pack: &LoadedCrashPack) -> bool {
    pack.pack
        .parsers
        .iter()
        .any(|parser| matches!(parser.entry, CodeEntry::Script { .. }))
        || pack
            .pack
            .inspectors
            .iter()
            .any(|inspector| matches!(inspector.entry, CodeEntry::Script { .. }))
}

/// Start a development folder's script so its parser exports exist. `--allow-code` was checked by
/// the caller; this is the only place a loose crash file's adapter runs code the user allows.
fn activate_folder_parser(
    host: &Arc<dyn ScriptHost>,
    ctx: &agora_core::ctx::Ctx,
    folder: &Path,
    plugin_id: &str,
) -> anyhow::Result<()> {
    let manifest = agora_core::plugins::install::read_folder_manifest(folder)?;
    let Some(entrypoint) = manifest.entrypoint.clone() else {
        anyhow::bail!(
            "{} contributes script crash code but its manifest names no entrypoint",
            folder.display()
        );
    };
    let id = PluginId::parse(plugin_id)?;
    // A folder may reuse the id of an installed plugin. The folder's code is the one the user
    // asked to run, so it wins for this process.
    let _ = host.deactivate(&id);
    host.activate(
        ActivationRequest {
            plugin_id: id,
            package_root: folder.to_path_buf(),
            data_root: ctx.paths.root().to_path_buf(),
            entrypoint,
            memory_limit_bytes: ActivationRequest::DEFAULT_MEMORY_LIMIT,
            stack_limit_bytes: ActivationRequest::DEFAULT_STACK_LIMIT,
            api_version: agora_plugin_api::host_api_version_string(),
            settings: serde_json::json!({}),
        },
        Arc::new(NoopBridge),
    )?;
    Ok(())
}

/// A parser only needs the scoped reads the crash contract gives it. Any other host call is
/// answered with nothing, so a development folder cannot reach an instance from here.
struct NoopBridge;

impl agora_plugin_api::host::HostBridge for NoopBridge {
    fn call(
        &self,
        _plugin_id: &PluginId,
        request: agora_plugin_api::protocol::HostRequest,
    ) -> agora_plugin_api::protocol::HostResponse {
        agora_plugin_api::protocol::HostResponse::Ok {
            request_id: request.request_id,
            value: serde_json::Value::Null,
        }
    }

    fn log(
        &self,
        _plugin_id: &PluginId,
        _level: agora_plugin_api::protocol::LogLevel,
        _message: &str,
    ) {
    }
}

fn print_text(output: &AnalyzeOutput) {
    if !output.read_any() {
        // Nothing was read, so there is no diagnosis to state: say what happened to each file.
        println!("Agora could not read these files, so it has nothing to diagnose.");
        print_files(output);
        return;
    }
    print_answer(&output.answer, &output.files);
}

/// Print a stored answer (the read-back path for `crash last` / `crash show`).
pub fn print_stored(
    stored: &agora_core::crash_live::SessionAnswer,
    json: bool,
) -> anyhow::Result<()> {
    use agora_core::crash_live::StoredAnswer;
    if json {
        println!("{}", serde_json::to_string_pretty(stored)?);
        return Ok(());
    }
    match &stored.answer {
        StoredAnswer::Analyzed { answer, files, .. } => print_answer(answer, files),
        StoredAnswer::NothingToRead { why } => {
            println!("Agora has no crash evidence to diagnose for this session.");
            println!("{why}");
        }
        StoredAnswer::CouldNotAnalyze { why } => {
            println!("Agora could not analyze this session.");
            println!("{why}");
        }
    }
    Ok(())
}

fn print_answer(
    answer: &agora_game_api::crash::CrashAnswer,
    files: &[agora_core::crash_engine::AnalyzedFile],
) {
    println!("{}", english(&answer.headline));
    println!("How sure: {}", answer.level.label());
    if let Some(cause) = answer.cause {
        println!("Likely cause: {}", cause.label());
    }

    if !answer.trust_notes.is_empty() {
        println!("Notes:");
        for note in &answer.trust_notes {
            println!("  - {}", english(&note.text));
        }
    }

    if !answer.candidates.is_empty() {
        println!("Suspects:");
        for candidate in &answer.candidates {
            println!("  - {}", suspect_line(candidate));
        }
    }

    if !answer.findings.is_empty() {
        println!("Findings:");
        for finding in &answer.findings {
            println!(
                "  - {} {}: {} (from {})",
                level_word(finding.level),
                cause_words(finding.cause),
                english(&finding.headline),
                finding.source.plugin_name
            );
        }
    }

    if !answer.inspections.is_empty() {
        println!("Inspections:");
        for inspection in &answer.inspections {
            let detail = inspection
                .detail
                .as_ref()
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default();
            println!(
                "  - {} [{}]{detail} (from {})",
                inspection.target,
                inspect_words(inspection.result),
                inspection.source.plugin_name
            );
        }
    }

    // A rule that hit its branch limit is a note for pack authors, not a player-facing check. The
    // JSON answer still carries it; this list is the one a person reads.
    let player_checks = player_could_not_check(&answer.could_not_check);
    if !player_checks.is_empty() {
        println!("Could not check:");
        // Several rules often miss the same thing; say it once, with how many.
        let mut lines: Vec<(String, usize)> = Vec::new();
        for check in player_checks {
            let plugin = check
                .source
                .as_ref()
                .map(|source| source.plugin_name.as_str())
                .unwrap_or("Agora");
            let detail = check
                .detail
                .as_ref()
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default();
            let line = format!(
                "{}: {}{detail} (from {plugin})",
                check.subject,
                reason_words(check.reason)
            );
            match lines.iter_mut().find(|(seen, _)| *seen == line) {
                Some((_, count)) => *count += 1,
                None => lines.push((line, 1)),
            }
        }
        for (line, count) in lines {
            if count > 1 {
                println!("  - {line} ({count} rules)");
            } else {
                println!("  - {line}");
            }
        }
    }

    print_file_list(files);
}

fn print_each_text(outputs: &[AnalyzeOutput]) {
    for output in outputs {
        println!("{}", output.record.artifact);
        if !output.read_any() {
            println!("  Agora could not read this crash.");
            println!();
            continue;
        }
        let answer = &output.answer;
        println!("  {}", english(&answer.headline));
        for note in &answer.trust_notes {
            println!("  Note: {}", english(&note.text));
        }
        if !answer.candidates.is_empty() {
            println!("  Suspects:");
            for candidate in answer.candidates.iter().take(3) {
                println!("    - {}", suspect_line(candidate));
            }
        }
        println!();
    }
    let records: Vec<_> = outputs.iter().map(|output| output.record.clone()).collect();
    print_history(&summarize(&records));
}

fn print_history(summary: &CrashHistory) {
    println!(
        "Across {} crashes. This is a count of how often each suspect came up, not a conclusion about the cause.",
        summary.crashes
    );
    if summary.suspects.is_empty() {
        println!("Suspects: none was named.");
    } else {
        println!("Suspects:");
        for owner in &summary.suspects {
            print_history_owner(owner);
        }
    }
    if !summary.always_running.is_empty() {
        println!("Always running (a framework, or part of one; appears in many crashes for that reason):");
        for owner in &summary.always_running {
            print_history_owner(owner);
        }
    }
    if summary.unreadable > 0 {
        println!(
            "Could not read: {} {}.",
            summary.unreadable,
            crashes_word(summary.unreadable)
        );
    }
    println!(
        "Named nobody: {} {}.",
        summary.named_nobody,
        crashes_word(summary.named_nobody)
    );
}

fn print_history_owner(owner: &HistoryOwner) {
    println!(
        "  - {}: named in {} {} ({} as the top suspect), {} distinct {}",
        owner_name(&owner.owner),
        owner.crashes_named,
        crashes_word(owner.crashes_named),
        owner.crashes_top,
        owner.distinct_places,
        places_word(owner.distinct_places)
    );
}

fn crashes_word(count: usize) -> &'static str {
    if count == 1 {
        "crash"
    } else {
        "crashes"
    }
}

fn places_word(count: usize) -> &'static str {
    if count == 1 {
        "crash place"
    } else {
        "crash places"
    }
}

pub(crate) fn suspect_line(candidate: &agora_game_api::crash::Candidate) -> String {
    let risk = candidate
        .save_risk
        .map(save_risk_words)
        .map(|words| format!(" - {words}"))
        .unwrap_or_default();
    let also = if candidate.also_provided_by.is_empty() {
        String::new()
    } else {
        format!(
            " (also provided by {})",
            candidate.also_provided_by.join(", ")
        )
    };
    format!(
        "{}: {}{risk}{also}",
        owner_name(&candidate.owner),
        candidate.level.label()
    )
}

fn save_risk_words(label: SaveRiskLabel) -> &'static str {
    match label {
        SaveRiskLabel::Safe => "safe to test on your save",
        SaveRiskLabel::Risky => "risky: test on a new game or a backup of your save",
        SaveRiskLabel::Unknown => "not sure: back up your save first",
    }
}

fn print_files(output: &AnalyzeOutput) {
    print_file_list(&output.files);
}

fn print_file_list(files: &[agora_core::crash_engine::AnalyzedFile]) {
    if files.is_empty() {
        return;
    }
    println!("Files:");
    for file in files {
        match (&file.read_by, file.read_by_extra.first()) {
            (Some(reader), _) => {
                let how = if file.snippet { "a pasted snippet" } else { "" };
                if how.is_empty() {
                    println!("  {}: read by {}", file.name, reader.plugin_name);
                } else {
                    println!("  {}: read by {} as {how}", file.name, reader.plugin_name);
                }
            }
            (None, Some(reader)) => {
                println!(
                    "  {}: no primary reader; read alongside by {}",
                    file.name, reader.plugin_name
                );
            }
            (None, None) => println!(
                "  {}: {}",
                file.name,
                file.reason
                    .as_deref()
                    .unwrap_or("not recognised by the crash rules Agora has installed")
            ),
        }
        for reader in &file.also_recognised_by {
            println!(
                "    also recognised by {}/{} (not run; one primary reads a file)",
                reader.plugin_name, reader.parser_id
            );
        }
    }
}

fn level_word(level: agora_game_api::crash::Level) -> &'static str {
    match level {
        agora_game_api::crash::Level::NotSure => "Not sure",
        agora_game_api::crash::Level::Possible => "Possible",
        agora_game_api::crash::Level::Likely => "Likely",
        agora_game_api::crash::Level::VeryLikely => "Very likely",
    }
}

/// How a finding's cause reads in a sentence: "Likely a setting: ...".
fn cause_words(cause: agora_game_api::crash::Cause) -> &'static str {
    use agora_game_api::crash::Cause;
    match cause {
        Cause::Mod => "a mod",
        Cause::VersionMismatch => "a version mismatch",
        Cause::MissingRequirement => "a missing requirement",
        Cause::File => "a file",
        Cause::Setting => "a setting",
        Cause::Save => "a save",
        Cause::Memory => "a memory problem",
        Cause::Driver => "a driver problem",
        Cause::GameInstall => "a game install problem",
        Cause::Other => "another cause",
    }
}

pub(crate) fn english(text: &LocalText) -> &str {
    text.get("en").map(String::as_str).unwrap_or("")
}

fn inspect_words(result: agora_game_api::crash::InspectResult) -> &'static str {
    use agora_game_api::crash::InspectResult;
    match result {
        InspectResult::Pass => "pass",
        InspectResult::Fail => "fail",
        InspectResult::Unknown => "unknown",
    }
}

/// The checks a person can read. A rule's branch-limit note, a fact kind no parser covered, and a
/// log skipped on purpose are notes for the pack author; the JSON answer keeps them, but they are
/// not "could not check" a player can act on.
fn player_could_not_check(checks: &[CouldNotCheck]) -> Vec<&CouldNotCheck> {
    checks
        .iter()
        .filter(|check| {
            !matches!(
                check.reason,
                CouldNotCheckReason::TooManyMatches
                    | CouldNotCheckReason::NotCovered
                    | CouldNotCheckReason::SkippedOnPurpose
            )
        })
        .collect()
}

fn reason_words(reason: CouldNotCheckReason) -> &'static str {
    match reason {
        CouldNotCheckReason::NotCovered => "no parser looked for it",
        CouldNotCheckReason::AbsentFromArtifact => "the file does not contain it",
        CouldNotCheckReason::VersionUnknown => "the version could not be judged",
        CouldNotCheckReason::CodeFailed => "a parser failed",
        CouldNotCheckReason::InspectorMissing => "no inspector is installed",
        CouldNotCheckReason::NotRetained => "Agora did not keep these bytes",
        CouldNotCheckReason::SkippedOnPurpose => "it was skipped on purpose",
        CouldNotCheckReason::TooManyMatches => "the rule matched too many times",
        CouldNotCheckReason::InstanceIncomplete => "the instance could not supply it",
    }
}

/// When a session ran and how it ended, for telling a reader which answer they are seeing.
fn describe_session(session: &agora_core::crash_live::SessionBrief) -> String {
    let how = match session.verdict {
        Some(SessionVerdict::Crashed { .. }) => "crashed",
        Some(SessionVerdict::FailedToStart) => "did not start",
        Some(SessionVerdict::Froze) => "froze",
        Some(SessionVerdict::Stopped) => "was stopped",
        Some(SessionVerdict::Normal) => "closed normally",
        Some(SessionVerdict::ClosedUnknown) => "ended, but Agora could not tell how",
        None => "its ending was not recorded",
    };
    match &session.ended_at {
        Some(ended) => format!("that ended {ended} ({how})"),
        None => format!("that started {} ({how})", session.started_at),
    }
}

/// The one-line answer for `crash list`: the engine's headline, or why it has none.
fn crash_answer_summary(answer: &agora_core::crash_live::StoredAnswer) -> String {
    use agora_core::crash_live::StoredAnswer;
    match answer {
        StoredAnswer::Analyzed { answer, .. } => answer
            .headline
            .get("en")
            .cloned()
            .unwrap_or_else(|| "an answer with no headline".to_string()),
        StoredAnswer::NothingToRead { why } => format!("nothing to read: {why}"),
        StoredAnswer::CouldNotAnalyze { why } => format!("could not analyze: {why}"),
    }
}

/// Close this instance's sessions nobody watched to the end and diagnose the evidence written
/// since they started, before a stored answer is read. Best effort: a failed pack load is reported
/// and the answers already stored are still read.
pub(crate) fn catch_up_crash_answers(ctx: &agora_core::ctx::Ctx, instance: &str) {
    let live = match load_live_packs(ctx) {
        Ok(live) => live,
        Err(error) => {
            eprintln!("Warning: unwatched crash sessions were not checked: {error}");
            return;
        }
    };
    let instances = agora_game_minecraft::installed_content::MinecraftInstanceProvider;
    let report = agora_core::crash_live::catch_up(
        ctx,
        instance,
        agora_core::crash_live::LivePacks {
            packs: &live.packs,
            built_in: &live.built_in,
            host: live.host.as_ref(),
            instances: Some(&instances),
        },
    );
    for session in report.sessions {
        if session.answer.is_some() {
            eprintln!(
                "Closed session '{}', which was not watched to the end, and checked it for a crash.",
                session.session_id
            );
        }
    }
    report_user_files_catch_up(report.user_files.as_ref());
}

/// Say what a catch-up did with per-user files, including the command to finish a restore that is
/// still blocked. Never returns success for a journal that is still swapped in.
pub(crate) fn report_user_files_catch_up(user: Option<&agora_core::crash_live::UserFilesCatchUp>) {
    let Some(user) = user else {
        return;
    };
    if let Some(error) = &user.error {
        eprintln!(
            "Warning: {}",
            agora_core::game_user_files::restore_failure_message(error, &user.game, &user.store)
        );
    } else if user.restored > 0 {
        eprintln!(
            "Restored {} per-user file(s); {} changed during the session and stayed in the instance.",
            user.restored, user.changed
        );
    }
}

pub(crate) async fn run_crash_command(
    action: CrashCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        CrashCmd::Parity(action) => cli_content_parity::run_crash(action, ctx, output_fmt)?,
        CrashCmd::List { instance } => {
            catch_up_crash_answers(ctx, &instance);
            let conn = ctx.db()?;
            let answers = agora_core::crash_live::answers_for_instance(&conn, &instance)?;
            if answers.is_empty() {
                anyhow::bail!("No crash answer is stored for instance '{instance}'.");
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&answers)?);
            } else {
                let rows: Vec<Vec<String>> = answers
                    .iter()
                    .map(|stored| {
                        vec![
                            stored.session_id.clone(),
                            stored.created_at.clone(),
                            crash_answer_summary(&stored.answer),
                        ]
                    })
                    .collect();
                crate::print_table(&["Session", "When", "Answer"], &rows);
            }
        }
        CrashCmd::Inspect { instance, file } => {
            // Reading one raw crash report is a file operation, not a diagnosis: keep it and
            // name no parser. The stored answers are read by `last` and `show`.
            let valid = std::path::Path::new(&file)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == file);
            if !valid {
                anyhow::bail!("Invalid crash log filename.");
            }
            let path = ctx
                .paths
                .instance_dir(&instance)?
                .join("crash-reports")
                .join(&file);
            let content = std::fs::read_to_string(&path)
                .map_err(|error| anyhow::anyhow!("Could not read crash log '{file}': {error}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "filename": file,
                        "content": content,
                    })
                );
            } else {
                println!("{}", content);
            }
        }
        CrashCmd::Analyze {
            files,
            paste,
            each,
            instance,
            plugin_dirs,
            game_version,
            allow_code,
            facts,
        } => {
            run(
                ctx,
                AnalyzeArgs {
                    files,
                    paste,
                    each,
                    instance,
                    plugin_dirs,
                    game_version,
                    allow_code,
                    facts,
                    json,
                },
            )
            .await?;
        }
        CrashCmd::Last { instance } => {
            catch_up_crash_answers(ctx, &instance);
            let conn = ctx.db()?;
            let context = agora_core::crash_live::latest_answer_with_context(&conn, &instance)?;
            let newest_session = context.newest_session.as_ref();
            let newest_has_answer = newest_session.is_some_and(|newest| {
                context
                    .answer
                    .as_ref()
                    .is_some_and(|answer| answer.session_id == newest.session_id)
            });
            if json {
                let mut value = match &context.answer {
                    Some(answer) => match serde_json::to_value(answer)? {
                        serde_json::Value::Object(map) => map,
                        _ => serde_json::Map::new(),
                    },
                    None => serde_json::Map::new(),
                };
                value.insert(
                    "newest_session".to_string(),
                    serde_json::to_value(newest_session)?,
                );
                value.insert(
                    "answer_session".to_string(),
                    serde_json::to_value(&context.answer_session)?,
                );
                value.insert(
                    "newest_session_has_answer".to_string(),
                    serde_json::Value::Bool(newest_has_answer),
                );
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::Value::Object(value))?
                );
            } else {
                if let Some(newest) = newest_session {
                    if !newest_has_answer {
                        println!(
                            "The newest session {} has no crash answer yet.",
                            describe_session(newest)
                        );
                    }
                }
                match (&context.answer, &context.answer_session) {
                    (Some(stored), Some(session)) => {
                        println!(
                            "This answer is for the session {}.",
                            describe_session(session)
                        );
                        print_stored(stored, false)?;
                    }
                    (Some(stored), None) => {
                        println!(
                            "This answer is for session {}, which the session history no longer lists.",
                            stored.session_id
                        );
                        print_stored(stored, false)?;
                    }
                    (None, _) => {
                        if newest_session.is_none() {
                            println!(
                                "No session or crash answer is stored for instance '{instance}'."
                            );
                        } else {
                            println!("No earlier crash answer is stored for this instance.");
                        }
                    }
                }
            }
        }
        CrashCmd::Show { session } => {
            let conn = ctx.db()?;
            if let Some(record) = agora_core::session_ledger::get(&conn, &session)? {
                catch_up_crash_answers(ctx, &record.instance_id);
            }
            let conn = ctx.db()?;
            let Some(stored) = agora_core::crash_live::answer_for_session(&conn, &session)? else {
                anyhow::bail!("No crash answer is stored for session '{session}'.");
            };
            print_stored(&stored, json)?;
        }
        CrashCmd::Patterns { instance } => {
            run_patterns(ctx, &instance, json)?;
        }
        CrashCmd::Investigate {
            instance,
            files,
            since,
        } => {
            investigate(ctx, &instance, &files, since.as_deref(), json).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;

    fn check(reason: CouldNotCheckReason) -> CouldNotCheck {
        CouldNotCheck {
            reason,
            subject: "a rule".to_string(),
            detail: None,
            source: None,
        }
    }

    #[test]
    fn an_author_note_is_not_a_player_facing_check() {
        let checks = vec![
            check(CouldNotCheckReason::TooManyMatches),
            check(CouldNotCheckReason::NotCovered),
            check(CouldNotCheckReason::SkippedOnPurpose),
            check(CouldNotCheckReason::CodeFailed),
        ];
        let shown = player_could_not_check(&checks);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].reason, CouldNotCheckReason::CodeFailed);
        assert!(player_could_not_check(&[check(CouldNotCheckReason::TooManyMatches)]).is_empty());
        assert!(player_could_not_check(&[check(CouldNotCheckReason::NotCovered)]).is_empty());
        assert!(player_could_not_check(&[check(CouldNotCheckReason::SkippedOnPurpose)]).is_empty());
    }

    #[test]
    fn a_log_skipped_on_purpose_is_not_a_player_facing_check() {
        let skipped = crash_history::SkippedLog {
            source_id: "logs".to_string(),
            name: "older-1.txt".to_string(),
            reason: "it belongs to the crash being analysed".to_string(),
            intentional: true,
        };
        let note = skipped_log_note(&skipped);
        assert_eq!(note.reason, CouldNotCheckReason::SkippedOnPurpose);
        assert!(player_could_not_check(std::slice::from_ref(&note)).is_empty());

        let limitation = skipped_log_note(&crash_history::SkippedLog {
            intentional: false,
            ..skipped
        });
        assert_eq!(limitation.reason, CouldNotCheckReason::NotRetained);
        assert_eq!(
            player_could_not_check(std::slice::from_ref(&limitation)).len(),
            1
        );
    }

    // --- CLI parser tests for crash commands ---

    #[test]
    fn crash_list_parses() {
        let cli =
            Cli::try_parse_from(["agora", "crash", "list", "my-instance"]).expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Crash {
                action: CrashCmd::List { .. }
            }
        ));
    }

    #[test]
    fn crash_inspect_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "crash",
            "inspect",
            "my-instance",
            "crash-2024-01-01.txt",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Crash {
                action: CrashCmd::Inspect { .. }
            }
        ));
    }

    #[test]
    fn crash_last_and_show_parse() {
        let last =
            Cli::try_parse_from(["agora", "crash", "last", "my-instance"]).expect("should parse");
        assert!(matches!(
            last.command,
            Commands::Crash {
                action: CrashCmd::Last { .. }
            }
        ));
        let show =
            Cli::try_parse_from(["agora", "crash", "show", "session-1"]).expect("should parse");
        assert!(matches!(
            show.command,
            Commands::Crash {
                action: CrashCmd::Show { .. }
            }
        ));
    }

    #[test]
    fn crash_patterns_parses() {
        let cli = Cli::try_parse_from(["agora", "crash", "patterns", "my-instance"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Crash {
                action: CrashCmd::Patterns { .. }
            }
        ));
    }

    #[test]
    fn crash_investigate_parses() {
        let cli = Cli::try_parse_from(["agora", "crash", "investigate", "my-instance"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Crash {
                action: CrashCmd::Investigate { .. }
            }
        ));
    }

    #[test]
    fn crash_analyze_parses_files_and_flags() {
        let cli = Cli::try_parse_from([
            "agora",
            "crash",
            "analyze",
            "friend-crash.txt",
            "forum-log.txt",
            "--plugin-dir",
            "./crash-rules",
            "--game-version",
            "1.2.3",
            "--allow-code",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Crash {
                action:
                    CrashCmd::Analyze {
                        files,
                        paste,
                        each,
                        instance,
                        plugin_dirs,
                        game_version,
                        allow_code,
                        facts,
                    },
            } => {
                assert_eq!(files.len(), 2);
                assert!(!paste);
                assert!(!each);
                assert_eq!(instance, None);
                assert_eq!(plugin_dirs.len(), 1);
                assert_eq!(game_version.as_deref(), Some("1.2.3"));
                assert!(allow_code);
                assert!(!facts);
            }
            _ => panic!("expected crash analyze"),
        }
    }

    #[test]
    fn crash_analyze_takes_an_instance_for_inspection() {
        let cli = Cli::try_parse_from([
            "agora",
            "crash",
            "analyze",
            "friend-crash.txt",
            "--instance",
            "my-instance",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Crash {
                action: CrashCmd::Analyze { instance, .. },
            } => assert_eq!(instance.as_deref(), Some("my-instance")),
            _ => panic!("expected crash analyze"),
        }
    }

    #[test]
    fn crash_analyze_each_parses_as_a_flag_with_files() {
        let cli =
            Cli::try_parse_from(["agora", "crash", "analyze", "--each", "one.log", "two.log"])
                .expect("should parse");
        match cli.command {
            Commands::Crash {
                action: CrashCmd::Analyze { files, each, .. },
            } => {
                assert!(each);
                assert_eq!(files.len(), 2);
            }
            _ => panic!("expected crash analyze"),
        }
    }

    #[test]
    fn crash_analyze_paste_reads_stdin_without_files() {
        let cli = Cli::try_parse_from(["agora", "crash", "analyze", "--paste"])
            .expect("--paste alone is enough");
        match cli.command {
            Commands::Crash {
                action: CrashCmd::Analyze { files, paste, .. },
            } => {
                assert!(paste);
                assert!(files.is_empty());
            }
            _ => panic!("expected crash analyze"),
        }
    }
}
