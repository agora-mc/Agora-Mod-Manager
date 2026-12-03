//! `agora pack list|add|update|remove|detach`: the pack merge adapter (MASTER_SPEC 34.7).
//!
//! Every changing command is the same three steps: plan the operation through
//! `PackService`, turn the flags into answers on the planner's *own* options
//! (never into a hash of our own), then apply only what the review allows.
//! What a merge does is decided by `pack_planner` (§34.4); what lives here is
//! argument parsing, the review's text and JSON, and the questions a user has to
//! answer before anything changes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use agora_core::ctx::Ctx;
use agora_core::pack_state::{
    self, ContentIdentity, PackMember, PackPins, PackRole, SameModAnswer,
};
use agora_game_minecraft::pack_planner::{
    Decision, Issue, PathVersion, Plan, ReviewChoices, VersionReason,
};
use agora_game_minecraft::pack_service::{
    PackApplyOutcome, PackOperation, PackService, ProviderRelease, ReviewedPackPlan,
};
use clap::{Args, Subcommand};

use crate::OutputFormat;

#[derive(Subcommand)]
pub enum PackMergeCmd {
    /// List the packs merged into an instance, base pack included.
    List {
        /// Instance ID.
        instance: String,
    },
    /// Merge a pack into an instance: from an .mrpack file, or from a content provider.
    Add(AddArgs),
    /// Update one member (or every member) from its provider or a local archive.
    Update(UpdateArgs),
    /// Remove a merged pack, putting back the files it displaced.
    Remove {
        /// Instance ID.
        instance: String,
        /// Member ID from `agora pack list`.
        member: String,
        #[command(flatten)]
        change: ChangeFlags,
    },
    /// Stop tracking a merged pack but keep everything it installed.
    Detach {
        /// Instance ID.
        instance: String,
        /// Member ID from `agora pack list`.
        member: String,
        #[command(flatten)]
        change: ChangeFlags,
    },
}

#[derive(Args)]
pub struct AddArgs {
    /// Instance ID.
    pub instance: String,
    /// The .mrpack file to merge in.
    #[arg(required_unless_present = "provider", conflicts_with = "provider")]
    pub archive: Option<PathBuf>,
    /// Content provider to take the pack from, e.g. `modrinth` (with --project).
    #[arg(long, requires = "project")]
    pub provider: Option<String>,
    /// Project ID on that provider (with --provider).
    #[arg(long)]
    pub project: Option<String>,
    /// Version ID on that provider (with --provider; omit to let the provider choose).
    #[arg(long, requires = "provider")]
    pub version: Option<String>,
    /// Merge provider files that publish no integrity information, for this command only.
    #[arg(long, requires = "provider")]
    pub allow_unverified: bool,
    #[command(flatten)]
    pub change: ChangeFlags,
}

#[derive(Args)]
pub struct UpdateArgs {
    /// Instance ID.
    pub instance: String,
    /// Member ID to update (repeatable; default: every member). A path to an
    /// .mrpack here updates the base pack from that archive, as the older form did.
    pub members: Vec<String>,
    /// Update this member from a local archive instead of its provider.
    #[arg(long, value_name = "ARCHIVE")]
    pub file: Option<PathBuf>,
    /// Re-read files from a provider that publish no integrity information, for this command only.
    #[arg(long)]
    pub allow_unverified: bool,
    /// Accepted for the older form. The pack merge takes the instance lock and refuses while the
    /// game is running, so this cannot let it through: stop the game and rerun without it.
    #[arg(long)]
    pub while_running: bool,
    #[command(flatten)]
    pub change: ChangeFlags,
}

/// The flags every changing pack command takes (§34.7).
#[derive(Args, Clone, Default)]
pub struct ChangeFlags {
    /// Print what would change and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Apply the change. Without it the review is printed and nothing is written.
    #[arg(long)]
    pub yes: bool,
    /// Keep the version that is installed (the default).
    #[arg(long = "keep-installed", conflicts_with = "take_pack")]
    pub keep_installed: bool,
    /// Take the pack's version wherever a version differs (default: keep the installed one).
    #[arg(long = "take-pack")]
    pub take_pack: bool,
    /// Keep your own file wherever the pack ships a different one (the default).
    #[arg(long = "keep-mine", conflicts_with = "take_pack_files")]
    pub keep_mine: bool,
    /// Take the pack's file wherever it ships a different one (default: keep yours).
    #[arg(long = "take-pack-files")]
    pub take_pack_files: bool,
    /// Apply even though a required dependency or one of the pack's own pins does not hold.
    /// Never implied by the other flags.
    #[arg(long = "allow-broken")]
    pub allow_broken: bool,
    /// Answer a look-alike question: `<ID>=same` or `<ID>=different` (repeatable).
    #[arg(long = "same-mod", value_name = "ID=SAME|DIFFERENT")]
    pub same_mod: Vec<String>,
    /// Keep your file for one conflicting path (repeatable; the keys `pack update-preview` lists).
    #[arg(long = "keep-ours", value_name = "KEY")]
    pub keep_ours: Vec<String>,
    /// Take the pack's file for one conflicting path (repeatable; the keys `pack update-preview` lists).
    #[arg(long = "take-theirs", value_name = "KEY")]
    pub take_theirs: Vec<String>,
}

pub(crate) async fn run(
    action: PackMergeCmd,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        PackMergeCmd::List { instance } => list(ctx, &instance, json),
        PackMergeCmd::Add(args) => add(ctx, args, json).await,
        PackMergeCmd::Update(args) => update(ctx, args, json).await,
        PackMergeCmd::Remove {
            instance,
            member,
            change,
        } => {
            let target = format!("member {member}");
            finish(
                ctx,
                &instance,
                Change::Remove,
                target,
                PackOperation::Remove(member),
                &change,
                json,
            )
            .await
        }
        PackMergeCmd::Detach {
            instance,
            member,
            change,
        } => {
            let target = format!("member {member}");
            finish(
                ctx,
                &instance,
                Change::Detach,
                target,
                PackOperation::Detach(member),
                &change,
                json,
            )
            .await
        }
    }
}

/// `--while-running` cannot be honoured: the merge plans under the instance's
/// mutation lock, which a running game holds against every pack change.
fn refuse_while_running(while_running: bool) -> anyhow::Result<()> {
    if while_running {
        anyhow::bail!(
            "A pack merge takes the instance lock and refuses while its game is running. Stop the game and rerun without --while-running."
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

fn list(ctx: &Ctx, instance: &str, json: bool) -> anyhow::Result<()> {
    let dir = instance_dir(ctx, instance)?;
    // A read-only connection: listing must not write, and a legacy instance's
    // baseline stays in `instance_pack_files` until something else writes (§34.3).
    let conn = ctx.db_read_only()?;
    let state = pack_state::read_instance(&dir, &conn, instance)?;
    let legacy = pack_state::read_existing(&dir)?.is_none();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "instance": instance,
                "legacy": legacy,
                "members": state.members,
            }))?
        );
        return Ok(());
    }
    if state.members.is_empty() {
        println!("'{instance}' has no pack members.");
        return Ok(());
    }
    println!(
        "{} pack member(s) in '{instance}'{}",
        state.members.len(),
        if legacy {
            " (read from the instance's own baseline: no agora-packs.json yet)"
        } else {
            ""
        }
    );
    for member in &state.members {
        print_member(member);
    }
    Ok(())
}

fn print_member(member: &PackMember) {
    let role = match member.role {
        PackRole::Base => "base",
        PackRole::Merged => "merged",
    };
    println!(
        "  {}  {role}{}",
        member.member_id,
        if member.kit { "  [kit]" } else { "" }
    );
    println!(
        "    pack: {}, provider {}, project {}",
        if member.source.display_name.is_empty() {
            "(unnamed)"
        } else {
            &member.source.display_name
        },
        member.source.provider,
        member.source.project.as_deref().unwrap_or("(none)")
    );
    println!(
        "    revision: {}, {} file(s) baselined",
        member
            .revision
            .version_number
            .as_deref()
            .or(member.revision.version_id.as_deref())
            .unwrap_or("(no version)"),
        member.baseline.len()
    );
    println!("    pins: {}", pins_text(&member.pins));
    if let Some(adapted) = &member.adapted_to {
        println!("    adapted to: {}", pins_text(adapted));
    }
    println!("    installed: {}", member.installed_at);
}

fn pins_text(pins: &PackPins) -> String {
    let word = |value: &Option<String>| value.clone().unwrap_or_else(|| "(unknown)".to_string());
    format!(
        "Minecraft {}, {} {}",
        word(&pins.minecraft),
        word(&pins.loader),
        word(&pins.loader_version)
    )
}

// ---------------------------------------------------------------------------
// add / update / remove / detach
// ---------------------------------------------------------------------------

/// The words one operation uses in its output.
#[derive(Clone, Copy)]
enum Change {
    Add,
    Update,
    Remove,
    Detach,
}

impl Change {
    fn verb(self) -> &'static str {
        match self {
            Self::Add => "Added",
            Self::Update => "Updated",
            Self::Remove => "Removed",
            Self::Detach => "Detached",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Update => "update",
            Self::Remove => "remove",
            Self::Detach => "detach",
        }
    }
}

async fn add(ctx: &Ctx, args: AddArgs, json: bool) -> anyhow::Result<()> {
    let (target, reviewed) = match (&args.archive, &args.provider) {
        (Some(archive), None) => (
            archive.display().to_string(),
            plan_operation(ctx, &args.instance, PackOperation::Add(archive.clone())).await?,
        ),
        (None, Some(provider)) => {
            let registry = provider_registry(ctx)?;
            let project = args
                .project
                .clone()
                .ok_or_else(|| anyhow::anyhow!("--provider needs --project."))?;
            let release = ProviderRelease {
                provider: provider.clone(),
                project: project.clone(),
                version: args.version.clone(),
                allow_unverified: args.allow_unverified,
            };
            (
                format!("{provider}:{project}"),
                PackService::new(ctx.clone())
                    .plan_provider_add(&args.instance, &registry, release)
                    .await?,
            )
        }
        _ => anyhow::bail!("Give an .mrpack path, or --provider with --project."),
    };
    finish_reviewed(
        ctx,
        &args.instance,
        Change::Add,
        target,
        reviewed,
        &args.change,
        json,
    )
    .await
}

async fn update(ctx: &Ctx, args: UpdateArgs, json: bool) -> anyhow::Result<()> {
    refuse_while_running(args.while_running)?;
    if let Some(archive) = &args.file {
        let member = single_member(&args.members, "--file")?;
        let target = format!("member {member} from {}", archive.display());
        let operation = PackOperation::UpdateFromFile {
            member_id: member,
            archive: archive.clone(),
        };
        return finish(
            ctx,
            &args.instance,
            Change::Update,
            target,
            operation,
            &args.change,
            json,
        )
        .await;
    }
    if args.members.len() == 1 && Path::new(&args.members[0]).is_file() {
        // The form `agora pack update <INSTANCE> <MRPACK>` that the CLI
        // documented before merging existed: the archive is the instance's
        // pack, next release. An instance with no member at all takes the
        // archive as its first pack, which is what that form did to a pack-free
        // instance.
        let archive = PathBuf::from(&args.members[0]);
        let target = archive.display().to_string();
        let operation = match base_member_of(ctx, &args.instance)? {
            Some(member) => PackOperation::UpdateFromFile {
                member_id: member,
                archive,
            },
            None => PackOperation::Add(archive),
        };
        return finish(
            ctx,
            &args.instance,
            Change::Update,
            target,
            operation,
            &args.change,
            json,
        )
        .await;
    }
    let target = if args.members.is_empty() {
        "every member".to_string()
    } else {
        format!("member(s) {}", args.members.join(", "))
    };
    let registry = provider_registry(ctx)?;
    let reviewed = PackService::new(ctx.clone())
        .plan_provider_update(
            &args.instance,
            &registry,
            &args.members,
            args.allow_unverified,
        )
        .await?;
    finish_reviewed(
        ctx,
        &args.instance,
        Change::Update,
        target,
        reviewed,
        &args.change,
        json,
    )
    .await
}

fn single_member(members: &[String], flag: &str) -> anyhow::Result<String> {
    match members {
        [member] => Ok(member.clone()),
        [] => anyhow::bail!(
            "{flag} names one member to update. Name it (see `agora pack list`), or update every member from its provider."
        ),
        _ => anyhow::bail!("{flag} names one member: one command reads one archive."),
    }
}

/// The instance's base member id, for the older `<INSTANCE> <MRPACK>` form.
/// `None` when the instance has no pack member at all.
fn base_member_of(ctx: &Ctx, instance: &str) -> anyhow::Result<Option<String>> {
    let dir = instance_dir(ctx, instance)?;
    let conn = ctx.db_read_only()?;
    let state = pack_state::read_instance(&dir, &conn, instance)?;
    Ok(state
        .members
        .iter()
        .find(|member| member.role == PackRole::Base)
        .map(|member| member.member_id.clone()))
}

/// Plan one `PackOperation` on a worker: planning hashes and stages files, and
/// a provider archive may download.
async fn plan_operation(
    ctx: &Ctx,
    instance: &str,
    operation: PackOperation,
) -> anyhow::Result<ReviewedPackPlan> {
    let ctx = ctx.clone();
    let instance = instance.to_string();
    tokio::task::spawn_blocking(move || PackService::new(ctx).plan(&instance, operation))
        .await
        .map_err(|error| anyhow::anyhow!("Pack planning task failed: {error}"))?
        .map_err(anyhow::Error::from)
}

async fn finish(
    ctx: &Ctx,
    instance: &str,
    change: Change,
    target: String,
    operation: PackOperation,
    flags: &ChangeFlags,
    json: bool,
) -> anyhow::Result<()> {
    let reviewed = plan_operation(ctx, instance, operation).await?;
    finish_reviewed(ctx, instance, change, target, reviewed, flags, json).await
}

/// Answer the review's questions from the flags, print it, and apply it only if
/// it allows and the user said `--yes`. With `--json` this prints exactly one
/// object: the review, and the outcome in it once the change is applied.
async fn finish_reviewed(
    ctx: &Ctx,
    instance: &str,
    change: Change,
    target: String,
    reviewed: ReviewedPackPlan,
    flags: &ChangeFlags,
    json: bool,
) -> anyhow::Result<()> {
    let choices = choices_from(reviewed.preview(), flags)?;
    let reviewed = if choices == ReviewChoices::default() {
        reviewed
    } else {
        replan(ctx, instance, reviewed, choices.clone()).await?
    };
    let mut review = review_json(instance, change, &target, reviewed.preview());

    if !json {
        print_review(instance, change, &target, &reviewed);
    }
    if !reviewed.preview().applicable {
        let blockers = blockers(reviewed.preview());
        if json {
            println!("{}", serde_json::to_string_pretty(&review)?);
        }
        for line in &blockers {
            eprintln!("  {line}");
        }
        anyhow::bail!(
            "Nothing was changed: {} question(s) or problem(s) above stand in the way.",
            blockers.len()
        );
    }
    if flags.dry_run {
        if json {
            println!("{}", serde_json::to_string_pretty(&review)?);
        } else {
            println!("Nothing was changed (--dry-run).");
        }
        return Ok(());
    }
    if !flags.yes {
        if json {
            println!("{}", serde_json::to_string_pretty(&review)?);
        }
        anyhow::bail!(
            "Nothing was changed. Rerun with --yes to apply this pack change to '{instance}'."
        );
    }

    let outcome = apply(ctx, instance, reviewed, choices).await?;
    if json {
        review["status"] = serde_json::json!("applied");
        review["outcome"] = outcome_value(&outcome);
        println!("{}", serde_json::to_string_pretty(&review)?);
    } else {
        print_outcome(instance, change, &outcome);
    }
    Ok(())
}

async fn replan(
    ctx: &Ctx,
    instance: &str,
    reviewed: ReviewedPackPlan,
    choices: ReviewChoices,
) -> anyhow::Result<ReviewedPackPlan> {
    let ctx = ctx.clone();
    let instance = instance.to_string();
    tokio::task::spawn_blocking(move || PackService::new(ctx).replan(&reviewed, &choices))
        .await
        .map_err(|error| anyhow::anyhow!("Pack review task failed: {error}"))?
        .map_err(anyhow::Error::from)
        .map_err(|error| anyhow::anyhow!("{error} (the review of '{instance}' changed)"))
}

async fn apply(
    ctx: &Ctx,
    instance: &str,
    reviewed: ReviewedPackPlan,
    choices: ReviewChoices,
) -> anyhow::Result<PackApplyOutcome> {
    let ctx = ctx.clone();
    let instance = instance.to_string();
    tokio::task::spawn_blocking(move || PackService::new(ctx).apply(&reviewed, &choices))
        .await
        .map_err(|error| anyhow::anyhow!("Pack apply task failed: {error}"))?
        .map_err(anyhow::Error::from)
        .map_err(|error| anyhow::anyhow!("{error} (the change to '{instance}' was not applied)"))
}

fn instance_dir(ctx: &Ctx, instance: &str) -> anyhow::Result<PathBuf> {
    let dir = ctx.paths.instance_dir(instance)?;
    if !dir.is_dir() {
        anyhow::bail!("Instance '{instance}' not found");
    }
    Ok(dir)
}

/// The content providers the desktop uses: Agora's own and any enabled plugin's.
fn provider_registry(ctx: &Ctx) -> anyhow::Result<agora_core::providers::ProviderRegistry> {
    let service = crate::cli_plugins::plugin_service(ctx);
    service.reload()?;
    let plugins = service.plugin_code_allowed().then_some(&service);
    Ok(agora_core::providers::ProviderRegistry::new(ctx, plugins))
}

// ---------------------------------------------------------------------------
// Flags to answers
// ---------------------------------------------------------------------------

/// Turn the flags into the planner's own answers. Every value comes from the
/// review: an option a decision already offers, never a hash computed here.
fn choices_from(plan: &Plan, flags: &ChangeFlags) -> anyhow::Result<ReviewChoices> {
    let mut choices = ReviewChoices::default();
    for decision in &plan.decisions {
        match decision {
            Decision::Version {
                identity, options, ..
            } if flags.take_pack => {
                choices
                    .versions
                    .insert(identity.clone(), pack_version(plan, identity, options)?);
            }
            Decision::File { path, options, .. } if flags.take_pack_files => {
                choices
                    .files
                    .insert(path.clone(), pack_file(plan, path, options)?);
            }
            Decision::PathCollision { path, options, .. } if flags.take_pack_files => {
                let offered = hash_options(options);
                choices
                    .files
                    .insert(path.clone(), pack_file(plan, path, &offered)?);
            }
            _ => {}
        }
    }
    // One answer per path, checked before the paths are resolved: a key given
    // both ways is a mistake whatever the key turns out to name.
    let mut answers: Vec<(&str, bool)> = Vec::new();
    for (key, take_theirs) in flags
        .keep_ours
        .iter()
        .map(|key| (key, false))
        .chain(flags.take_theirs.iter().map(|key| (key, true)))
    {
        if key.trim().is_empty() {
            anyhow::bail!("A conflict key cannot be empty.");
        }
        if answers.iter().any(|(answered, _)| answered == key) {
            anyhow::bail!(
                "'{key}' was answered more than once. Give each conflict one of --keep-ours or --take-theirs."
            );
        }
        answers.push((key, take_theirs));
    }
    for (key, take_theirs) in answers {
        let (path, choice) = path_answer(plan, key, take_theirs)?;
        choices.files.insert(path, choice);
    }
    choices.same_mod = same_mod_answers(plan, &flags.same_mod)?;
    choices.apply_anyway = flags.allow_broken;
    Ok(choices)
}

fn hash_options(options: &[Option<PathVersion>]) -> Vec<Option<String>> {
    options
        .iter()
        .map(|option| option.as_ref().map(|version| version.sha256.clone()))
        .collect()
}

/// One conflicting path answered by name. `keep_ours` keeps the instance's
/// file, `take_theirs` the pack's; both are options the review already offers.
fn path_answer(
    plan: &Plan,
    key: &str,
    take_theirs: bool,
) -> anyhow::Result<(String, Option<String>)> {
    let mut answered = None;
    for decision in &plan.decisions {
        match decision {
            Decision::File {
                path,
                options,
                default,
                ..
            } if path == key => {
                let choice = if take_theirs {
                    pack_file(plan, path, options)?
                } else {
                    default.clone()
                };
                answered = Some((path.clone(), choice));
            }
            Decision::PathCollision {
                path,
                options,
                default,
                ..
            } if path == key => {
                let choice = if take_theirs {
                    pack_file(plan, path, &hash_options(options))?
                } else {
                    default.as_ref().map(|version| version.sha256.clone())
                };
                answered = Some((path.clone(), choice));
            }
            _ => {}
        }
    }
    answered.ok_or_else(|| {
        anyhow::anyhow!(
            "'{key}' is not a conflict in this pack change. Check the paths the review lists."
        )
    })
}

/// The version this review's members want, which is the side `--take-pack`
/// means. Their baselines are the only place that names it.
fn pack_version(
    plan: &Plan,
    identity: &ContentIdentity,
    options: &[Option<String>],
) -> anyhow::Result<Option<String>> {
    let wanted = member_hashes(plan, identity);
    if wanted.is_empty() {
        anyhow::bail!(
            "No pack member in this change ships {} itself, so --take-pack has no version to take. Nothing was changed.",
            identity_label(identity)
        );
    }
    if wanted.len() > 1 {
        let listed = wanted.iter().copied().collect::<Vec<_>>().join(", ");
        anyhow::bail!(
            "More than one pack member wants a different version of {} ({listed}), so --take-pack cannot choose between them. Nothing was changed; drop one of the members, or use --keep-installed.",
            identity_label(identity)
        );
    }
    let side = wanted.iter().next().map(|hash| (*hash).to_string());
    if !options.contains(&side) {
        anyhow::bail!(
            "The review does not offer the pack's version of {} ({}). Nothing was changed; run `agora pack list` first.",
            identity_label(identity),
            side.as_deref().map(short).unwrap_or("absent")
        );
    }
    Ok(side)
}

fn member_hashes<'a>(plan: &'a Plan, identity: &ContentIdentity) -> BTreeSet<&'a str> {
    let mut hashes = BTreeSet::new();
    for member in &plan.pack_state.members {
        for file in &member.baseline {
            let matches = match identity {
                ContentIdentity::Project(project) => {
                    file.project.as_deref() == Some(project.as_str())
                }
                ContentIdentity::ProviderProject { provider, project } => {
                    file.project.as_deref() == Some(project.as_str())
                        && file
                            .provider
                            .as_deref()
                            .is_none_or(|recorded| recorded == provider.as_str())
                }
                ContentIdentity::Sha256(hash) => file.sha256 == *hash,
            };
            if matches {
                hashes.insert(file.sha256.as_str());
            }
        }
    }
    hashes
}

/// The file this review's members want at `path`, which is the side
/// `--take-pack-files` means.
fn pack_file(
    plan: &Plan,
    path: &str,
    options: &[Option<String>],
) -> anyhow::Result<Option<String>> {
    let wanted: BTreeSet<&str> = plan
        .pack_state
        .members
        .iter()
        .flat_map(|member| member.baseline.iter())
        .filter(|file| logical(&file.path) == logical(path))
        .map(|file| file.sha256.as_str())
        .collect();
    let side = match wanted.len() {
        0 => None,
        1 => wanted.iter().next().map(|hash| (*hash).to_string()),
        _ => {
            let listed = wanted.iter().copied().collect::<Vec<_>>().join(", ");
            anyhow::bail!(
                "Pack members disagree about '{path}' ({listed}), so --take-pack-files cannot choose. Nothing was changed; use --keep-mine, or answer that path with --take-theirs."
            );
        }
    };
    if !options.contains(&side) {
        anyhow::bail!(
            "The review does not offer the pack's copy of '{path}'. Nothing was changed."
        );
    }
    Ok(side)
}

/// A path without its Windows separators or its `.disabled` marker, which is how
/// the planner compares them.
fn logical(path: &str) -> String {
    let normal = path.replace('\\', "/");
    match normal.strip_suffix(".disabled") {
        Some(base) => base.to_string(),
        None => normal,
    }
}

fn same_mod_answers(plan: &Plan, specs: &[String]) -> anyhow::Result<Vec<SameModAnswer>> {
    let mut answers = Vec::new();
    for spec in specs {
        let (id, verdict) = spec.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "'{spec}' must be <ID>=same or <ID>=different, with the id the review names."
            )
        })?;
        let same = match verdict.trim().to_ascii_lowercase().as_str() {
            "same" => true,
            "different" => false,
            other => anyhow::bail!("'{other}' is not an answer; use same or different."),
        };
        let mut matched = false;
        for decision in &plan.decisions {
            if let Decision::SameMod {
                primary_id,
                first,
                second,
            } = decision
            {
                if primary_id.eq_ignore_ascii_case(id.trim()) {
                    matched = true;
                    answers.push(SameModAnswer {
                        first: first.clone(),
                        second: second.clone(),
                        same,
                    });
                }
            }
        }
        if !matched {
            anyhow::bail!(
                "'{id}' is not a look-alike question in this pack change. Answer one the review asks, with --same-mod <ID>=same|different."
            );
        }
    }
    Ok(answers)
}

// ---------------------------------------------------------------------------
// The review, in text
// ---------------------------------------------------------------------------

fn print_review(instance: &str, change: Change, target: &str, reviewed: &ReviewedPackPlan) {
    for warning in reviewed.warnings() {
        eprintln!("Warning: {warning}");
    }
    let plan = reviewed.preview();
    println!(
        "Pack {} for '{instance}' from {target}: {} mod decision(s), {} file decision(s), {} look-alike question(s), {} finding(s).",
        change.name(),
        count(plan, |decision| matches!(decision, Decision::Version { .. })),
        count(plan, |decision| matches!(
            decision,
            Decision::File { .. } | Decision::PathCollision { .. }
        )),
        count(plan, |decision| matches!(decision, Decision::SameMod { .. })),
        plan.issues.len()
    );
    if plan.already_installed {
        println!("This pack is already installed at this revision; nothing would change.");
        return;
    }
    print_versions(plan);
    print_files(plan);
    print_same_mod(plan);
    print_issues(plan);
    println!(
        "{}",
        if plan.applicable {
            "This change can be applied."
        } else {
            "This change cannot be applied yet: see the questions and problems below."
        }
    );
}

fn count(plan: &Plan, wanted: impl Fn(&Decision) -> bool) -> usize {
    plan.decisions
        .iter()
        .filter(|decision| wanted(decision))
        .count()
}

fn print_versions(plan: &Plan) {
    let decisions: Vec<&Decision> = plan
        .decisions
        .iter()
        .filter(|decision| matches!(decision, Decision::Version { .. }))
        .collect();
    if decisions.is_empty() {
        return;
    }
    println!("Mods: {} decision(s)", decisions.len());
    for decision in decisions {
        let Decision::Version {
            identity,
            reason,
            options,
            default,
            selected,
        } = decision
        else {
            continue;
        };
        println!(
            "  {}  {}  (selected {}, default {})",
            identity_label(identity),
            version_reason(*reason),
            option_text(selected),
            option_text(default)
        );
        for option in options {
            let mark = match (option == selected, option == default) {
                (_, true) => "  <- default",
                (true, false) => "  <- selected",
                _ => "",
            };
            println!("      option {}{mark}", option_text(option));
        }
    }
}

fn print_files(plan: &Plan) {
    let decisions: Vec<&Decision> = plan
        .decisions
        .iter()
        .filter(|decision| {
            matches!(
                decision,
                Decision::File { .. } | Decision::PathCollision { .. }
            )
        })
        .collect();
    if decisions.is_empty() {
        return;
    }
    println!("Files: {} decision(s)", decisions.len());
    for decision in decisions {
        match decision {
            Decision::File {
                path,
                reason,
                options,
                default,
                selected,
            } => {
                println!("  {path}  {}", reason.as_str());
                println!("      default: {}", option_text(default));
                for option in options {
                    let mark = if option == selected {
                        "  <- selected"
                    } else {
                        ""
                    };
                    println!("      option {}{mark}", option_text(option));
                }
            }
            Decision::PathCollision {
                path,
                options,
                selected,
                ..
            } => {
                println!("  {path}  two candidates for one path");
                for option in options {
                    match option {
                        Some(version) => println!(
                            "      option {} ({}){}",
                            short(&version.sha256),
                            identity_label(&version.identity),
                            if Some(version) == selected.as_ref() {
                                "  <- selected"
                            } else {
                                ""
                            }
                        ),
                        None => println!(
                            "      option leave it absent{}",
                            if selected.is_none() {
                                "  <- selected"
                            } else {
                                ""
                            }
                        ),
                    }
                }
            }
            _ => {}
        }
    }
}

fn print_same_mod(plan: &Plan) {
    for decision in &plan.decisions {
        if let Decision::SameMod {
            primary_id,
            first,
            second,
        } = decision
        {
            println!(
                "Same mod?  '{}' is claimed by {} and {} with no shared project or hash. Answer with --same-mod {primary_id}=same|different.",
                primary_id,
                identity_label(first),
                identity_label(second)
            );
        }
    }
}

fn print_issues(plan: &Plan) {
    if plan.issues.is_empty() {
        return;
    }
    println!("Dependencies: {} finding(s)", plan.issues.len());
    for issue in &plan.issues {
        println!("  {}", issue_line(issue));
    }
}

fn issue_line(issue: &Issue) -> String {
    match issue {
        Issue::VersionDifference { identity } => format!(
            "[DIFFERS] {} has more than one version in play.",
            identity_label(identity)
        ),
        Issue::PackPinNotMet {
            member_id,
            path: Some(path),
            expected,
            actual,
        } => format!(
            "[BROKEN] member {member_id}'s {path} needs {expected}, found {}.",
            actual.as_deref().unwrap_or("nothing")
        ),
        Issue::PackPinNotMet {
            member_id,
            path: None,
            expected,
            actual,
        } => format!(
            "[PIN] member {member_id} is pinned to {expected}, but the instance has {}. Migrating or adapting to the pack is not built yet (MASTER_SPEC 34.6).",
            actual.as_deref().unwrap_or("something else")
        ),
        Issue::RequiredDependency {
            path,
            dependency,
            wrong_version,
        } => format!(
            "[BROKEN] {path} requires '{dependency}', which is {}.",
            if *wrong_version {
                "installed at the wrong version"
            } else {
                "not installed"
            }
        ),
        Issue::DeclaredIncompatibility { path, incompatible } => {
            format!("[BROKEN] {path} declares itself incompatible with '{incompatible}'.")
        }
        Issue::CannotVerify { path, dependency } => match dependency {
            Some(dependency) => format!(
                "[UNKNOWN] {path} requires '{dependency}' and its version cannot be checked."
            ),
            None => format!("[UNKNOWN] {path} has no metadata, so its dependencies are unknown."),
        },
        Issue::RetainedDependency {
            path,
            required_by,
            dependency,
        } => format!("[KEPT] {path} stays because {required_by} requires '{dependency}'."),
        Issue::ProvidedIdCollision { id, identities } => format!(
            "[SHARED] '{id}' is provided by {} items; this does not block the change.",
            identities.len()
        ),
        Issue::MissingBytes { path, .. } => format!(
            "[MISSING] the bytes for '{path}' are no longer where the review found them. Review the change again."
        ),
        Issue::MissingOverride {
            identity,
            version_id,
        } => format!(
            "[MISSING] the version the player chose for {} ({version_id}) is not in this pack.",
            identity_label(identity)
        ),
    }
}

/// What the user still has to answer, and the flag that answers it. The merge
/// refuses to apply while any of these stands.
fn blockers(plan: &Plan) -> Vec<String> {
    let mut lines = Vec::new();
    for decision in &plan.decisions {
        if let Decision::SameMod {
            primary_id,
            first,
            second,
        } = decision
        {
            lines.push(format!(
                "[QUESTION] '{}' is claimed by {} and {}: answer --same-mod {primary_id}=same|different.",
                primary_id,
                identity_label(first),
                identity_label(second)
            ));
        }
    }
    for issue in &plan.issues {
        match issue {
            Issue::RequiredDependency { .. }
            | Issue::DeclaredIncompatibility { .. }
            | Issue::PackPinNotMet { path: Some(_), .. } => {
                lines.push(format!(
                    "{} Apply anyway with --allow-broken.",
                    issue_line(issue)
                ));
            }
            Issue::MissingBytes { .. }
            | Issue::MissingOverride { .. }
            | Issue::PackPinNotMet { path: None, .. } => {
                lines.push(format!(
                    "{} No flag applies this change; it is refused.",
                    issue_line(issue)
                ));
            }
            _ => {}
        }
    }
    lines
}

fn version_reason(reason: VersionReason) -> &'static str {
    match reason {
        VersionReason::DifferentVersions => "different versions",
        VersionReason::RemovedVsModified => "you deleted it, the pack changed it",
        VersionReason::ModifiedVsRemoved => "you changed it, the pack drops it",
        VersionReason::OverrideUnavailable => "your chosen version is no longer offered",
    }
}

fn option_text(option: &Option<String>) -> String {
    match option {
        Some(hash) => format!("{}…", short(hash)),
        None => "absent".to_string(),
    }
}

fn identity_label(identity: &ContentIdentity) -> String {
    match identity {
        ContentIdentity::Project(project) => format!("project:{project}"),
        ContentIdentity::ProviderProject { provider, project } => format!("{provider}:{project}"),
        ContentIdentity::Sha256(hash) => format!("sha256:{}", short(hash)),
    }
}

fn short(hash: &str) -> &str {
    &hash[..hash.len().min(16)]
}

fn print_outcome(instance: &str, change: Change, outcome: &PackApplyOutcome) {
    match &outcome.snapshot_id {
        Some(snapshot) => println!(
            "{} '{instance}': snapshot {snapshot} can undo this with `agora snapshots restore {instance} {snapshot}`.",
            change.verb()
        ),
        None => println!("{} '{instance}': nothing needed changing.", change.verb()),
    }
    if !outcome.kept_aside.is_empty() {
        println!(
            "Kept aside {} file(s) so removing the pack can put them back:",
            outcome.kept_aside.len()
        );
        for path in &outcome.kept_aside {
            println!("  {}", path.display());
        }
    }
    if outcome.cleanup_pending {
        println!(
            "The change was made, but its cleanup did not finish; the next Agora start finishes it."
        );
    }
}

// ---------------------------------------------------------------------------
// The review and the outcome, as JSON
// ---------------------------------------------------------------------------

fn review_json(instance: &str, change: Change, target: &str, plan: &Plan) -> serde_json::Value {
    serde_json::json!({
        "status": "planned",
        "instance": instance,
        "operation": change.name(),
        "source": target,
        "applicable": plan.applicable,
        "broken": plan.broken,
        "alreadyInstalled": plan.already_installed,
        "decisions": plan.decisions.iter().map(decision_json).collect::<Vec<_>>(),
        "issues": plan.issues.iter().map(issue_json).collect::<Vec<_>>(),
        "blockers": blockers(plan),
    })
}

fn outcome_value(outcome: &PackApplyOutcome) -> serde_json::Value {
    serde_json::json!({
        "snapshotId": outcome.snapshot_id,
        "keptAside": outcome
            .kept_aside
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>(),
        "cleanupPending": outcome.cleanup_pending,
    })
}

fn decision_json(decision: &Decision) -> serde_json::Value {
    match decision {
        Decision::Version {
            identity,
            reason,
            options,
            default,
            selected,
        } => serde_json::json!({
            "kind": "version",
            "identity": identity,
            "reason": version_reason(*reason),
            "options": options,
            "default": default,
            "selected": selected,
        }),
        Decision::File {
            path,
            reason,
            options,
            default,
            selected,
        } => serde_json::json!({
            "kind": "file",
            "path": path,
            "reason": reason.as_str(),
            "options": options,
            "default": default,
            "selected": selected,
        }),
        Decision::PathCollision {
            path,
            options,
            default,
            selected,
        } => serde_json::json!({
            "kind": "path_collision",
            "path": path,
            "options": options
                .iter()
                .map(|option| option.as_ref().map(path_version_json))
                .collect::<Vec<_>>(),
            "default": default.as_ref().map(path_version_json),
            "selected": selected.as_ref().map(path_version_json),
        }),
        Decision::SameMod {
            primary_id,
            first,
            second,
        } => serde_json::json!({
            "kind": "same_mod",
            "primaryId": primary_id,
            "first": first,
            "second": second,
        }),
        Decision::ApplyAnyway { selected } => serde_json::json!({
            "kind": "apply_anyway",
            "selected": selected,
        }),
    }
}

fn path_version_json(version: &PathVersion) -> serde_json::Value {
    serde_json::json!({ "identity": version.identity, "sha256": version.sha256 })
}

fn issue_json(issue: &Issue) -> serde_json::Value {
    match issue {
        Issue::VersionDifference { identity } => serde_json::json!({
            "kind": "version_difference",
            "identity": identity,
        }),
        Issue::PackPinNotMet {
            member_id,
            path,
            expected,
            actual,
        } => serde_json::json!({
            "kind": "pack_pin_not_met",
            "memberId": member_id,
            "path": path,
            "expected": expected,
            "actual": actual,
        }),
        Issue::RequiredDependency {
            path,
            dependency,
            wrong_version,
        } => serde_json::json!({
            "kind": "required_dependency",
            "path": path,
            "dependency": dependency,
            "wrongVersion": wrong_version,
        }),
        Issue::DeclaredIncompatibility { path, incompatible } => serde_json::json!({
            "kind": "declared_incompatibility",
            "path": path,
            "incompatible": incompatible,
        }),
        Issue::CannotVerify { path, dependency } => serde_json::json!({
            "kind": "cannot_verify",
            "path": path,
            "dependency": dependency,
        }),
        Issue::RetainedDependency {
            path,
            required_by,
            dependency,
        } => serde_json::json!({
            "kind": "retained_dependency",
            "path": path,
            "requiredBy": required_by,
            "dependency": dependency,
        }),
        Issue::ProvidedIdCollision { id, identities } => serde_json::json!({
            "kind": "provided_id_collision",
            "id": id,
            "identities": identities,
        }),
        Issue::MissingBytes { path, sha256 } => serde_json::json!({
            "kind": "missing_bytes",
            "path": path,
            "sha256": sha256,
        }),
        Issue::MissingOverride {
            identity,
            version_id,
        } => serde_json::json!({
            "kind": "missing_override",
            "identity": identity,
            "versionId": version_id,
        }),
    }
}
