//! `agora pack list|add|update|remove|detach`: the pack merge adapter (MASTER_SPEC 34.7).
//!
//! Every changing command is the same three steps: plan the operation through
//! `PackService`, turn the flags into answers on the planner's *own* options
//! (never into a hash of our own), then apply only what the review allows.
//! What a merge does is decided by `pack_planner` (§34.4); what lives here is
//! argument parsing, the review's text and JSON, and the questions a user has to
//! answer before anything changes.

use std::path::{Path, PathBuf};

use agora_core::ctx::Ctx;
use agora_core::pack_state::{
    self, ContentIdentity, PackMember, PackPins, PackRole, SameModAnswer,
};
use agora_game_minecraft::pack_planner::{
    ChangeKind, Decision, Issue, LocalArchiveChoice, PathVersion, PinMismatchChoice, Plan,
    ReviewChoices, VersionReason,
};
use agora_game_minecraft::pack_service::{
    CatalogSelection, PackApplyOutcome, PackOperation, PackService, ProviderRelease,
    ReviewedPackPlan,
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
    /// Merge a local, catalog or provider pack into an instance.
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
    /// A .mrpack or JSON pack manifest to merge in.
    #[arg(required_unless_present_any = ["provider", "catalog"], conflicts_with_all = ["provider", "catalog"])]
    pub archive: Option<PathBuf>,
    /// Curated catalog pack ID.
    #[arg(long, conflicts_with = "provider")]
    pub catalog: Option<String>,
    /// Locked catalog release. Defaults to the newest release, or the recipe if there are none.
    #[arg(long, requires = "catalog")]
    pub release: Option<String>,
    /// Content provider to take the pack from, e.g. `modrinth` (with --project).
    #[arg(long, requires = "project")]
    pub provider: Option<String>,
    /// Project ID on that provider (with --provider).
    #[arg(long, requires = "provider")]
    pub project: Option<String>,
    /// Version ID on that provider (with --provider; omit to let the provider choose).
    #[arg(long, requires = "provider")]
    pub version: Option<String>,
    /// Merge provider files that publish no integrity information, for this command only
    /// (with --provider, or --catalog for a catalog pack from a content source).
    #[arg(long)]
    pub allow_unverified: bool,
    /// Merge a catalog pack from a content source even though the source now serves something
    /// other than the version the curators reviewed; it merges as uncurated content.
    #[arg(long, requires = "catalog")]
    pub accept_changed: bool,
    #[command(flatten)]
    pub local: LocalArchiveFlags,
    #[command(flatten)]
    pub change: ChangeFlags,
}

#[derive(Args, Clone, Default, PartialEq, Eq)]
pub struct LocalArchiveFlags {
    /// Update the matching local member, or pick one with --update-member=ID.
    #[arg(
        long,
        require_equals = true,
        value_name = "ID",
        conflicts_with = "new_member"
    )]
    pub update_member: Option<Option<String>>,
    /// Add a separate member even though a local member has the same name.
    #[arg(long)]
    pub new_member: bool,
}

#[derive(Args)]
pub struct UpdateArgs {
    /// Instance ID.
    pub instance: String,
    /// Member ID to update (repeatable; default: every member). A path to an
    /// .mrpack here updates the base pack from that archive, as the older form
    /// did, or adds it as `pack add` does when the instance has no base.
    pub members: Vec<String>,
    /// Update this member from a local archive instead of its provider.
    #[arg(long, value_name = "ARCHIVE", conflicts_with = "release")]
    pub file: Option<PathBuf>,
    /// Choose a locked release for one catalog member, including a recipe member.
    #[arg(long)]
    pub release: Option<String>,
    /// Re-read files from a provider that publish no integrity information, for this command only.
    #[arg(long)]
    pub allow_unverified: bool,
    #[command(flatten)]
    pub local: LocalArchiveFlags,
    #[command(flatten)]
    pub change: ChangeFlags,
}

/// The flags every changing pack command takes (§34.7).
#[derive(Args, Clone, Default, PartialEq, Eq)]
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
    /// Allow this change while the game is running.
    #[arg(long)]
    pub while_running: bool,
    /// Take an undo snapshot before this change, even if the setting
    /// `snapshot_before_pack_changes` is off.
    #[arg(long, conflicts_with = "no_snapshot")]
    pub snapshot: bool,
    /// Skip the undo snapshot for this change, even if the setting asks for one. A change that
    /// migrates the instance always takes one.
    #[arg(long)]
    pub no_snapshot: bool,
    /// Move the instance to the incoming pack's exact runtime pins, then merge.
    #[arg(long, conflicts_with = "adapt")]
    pub migrate: bool,
    /// Resolve the incoming pack's mods for the instance's current runtime pins.
    #[arg(long)]
    pub adapt: bool,
    /// Answer a look-alike question: `<ID>=same` or `<ID>=different` (repeatable).
    #[arg(long = "same-mod", value_name = "ID=SAME|DIFFERENT")]
    pub same_mod: Vec<String>,
    /// Keep your file for one conflicting path (repeatable; the keys `pack update-preview` lists).
    #[arg(long = "keep-ours", value_name = "KEY")]
    pub keep_ours: Vec<String>,
    /// Take the pack's file for one conflicting path (repeatable; the keys `pack update-preview` lists).
    #[arg(long = "take-theirs", value_name = "KEY")]
    pub take_theirs: Vec<String>,
    /// Include a mod using the key printed in the review (repeatable).
    #[arg(long, value_name = "KEY")]
    pub include_mod: Vec<String>,
    /// Exclude a mod using the key printed in the review (repeatable).
    #[arg(long, value_name = "KEY")]
    pub exclude_mod: Vec<String>,
}

impl ChangeFlags {
    /// The player's answer for this change's undo snapshot; `None` follows the setting.
    fn undo_snapshot(&self) -> Option<bool> {
        match (self.snapshot, self.no_snapshot) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }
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
    if let Some(archive) = args.archive {
        return add_local(
            ctx,
            &args.instance,
            archive,
            false,
            &args.local,
            &args.change,
            json,
        )
        .await;
    }
    if args.local != LocalArchiveFlags::default() {
        anyhow::bail!("--update-member and --new-member require a local pack file.");
    }
    if args.allow_unverified && args.provider.is_none() && args.catalog.is_none() {
        anyhow::bail!("--allow-unverified needs --provider or --catalog.");
    }
    if let Some(id) = args.catalog {
        let selection = args
            .release
            .map_or(CatalogSelection::Latest, CatalogSelection::Release);
        let source = CatalogSource {
            accept_changed: args.accept_changed,
            allow_unverified: args.allow_unverified,
        };
        return add_catalog(
            ctx,
            &args.instance,
            id,
            selection,
            source,
            &args.change,
            json,
        )
        .await;
    }
    let (target, reviewed) = match &args.provider {
        Some(provider) => {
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
                    .with_allow_while_running(args.change.while_running)
                    .plan_provider_add(&args.instance, &registry, release)
                    .await
                    .map_err(crate::cli_govniche::low_security_hint)?,
            )
        }
        None => anyhow::bail!("Give a local pack file, --catalog, or --provider with --project."),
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

/// The answers a catalog pack from a content source can take (`--accept-changed`,
/// `--allow-unverified`); a curated recipe ignores them.
#[derive(Clone, Copy, Default)]
pub(crate) struct CatalogSource {
    pub accept_changed: bool,
    pub allow_unverified: bool,
}

/// Merge a catalog pack. One from a content source is checked against the plan the curators
/// pinned, as creating an instance from it is (`PackService::plan_catalog_add`).
pub(crate) async fn add_catalog(
    ctx: &Ctx,
    instance: &str,
    id: String,
    selection: CatalogSelection,
    source: CatalogSource,
    flags: &ChangeFlags,
    json: bool,
) -> anyhow::Result<()> {
    // A curated recipe needs no content provider, so a plugin that fails to load must not stop
    // it: fall back to Agora's own providers.
    let registry = provider_registry(ctx)
        .unwrap_or_else(|_| agora_core::providers::ProviderRegistry::new(ctx, None));
    let reviewed = PackService::new(ctx.clone())
        .with_allow_while_running(flags.while_running)
        .plan_catalog_add(
            instance,
            &registry,
            &id,
            selection,
            source.accept_changed,
            source.allow_unverified,
        )
        .await
        .map_err(|error| {
            if error.code() == "ERR_PROVIDER_PACK_CHANGED" {
                anyhow::anyhow!("{error} Re-run with --accept-changed to merge it as it is now.")
            } else {
                crate::cli_govniche::low_security_hint(error)
            }
        })?;
    finish_reviewed(
        ctx,
        instance,
        Change::Add,
        format!("catalog pack {id}"),
        reviewed,
        flags,
        json,
    )
    .await
}

pub(crate) async fn add_local(
    ctx: &Ctx,
    instance: &str,
    path: PathBuf,
    manifest_only: bool,
    local: &LocalArchiveFlags,
    flags: &ChangeFlags,
    json: bool,
) -> anyhow::Result<()> {
    let target = path.display().to_string();
    let operation = if manifest_only {
        PackOperation::AddManifest(path)
    } else {
        PackOperation::Add(path)
    };
    let reviewed = plan_operation(ctx, instance, operation, flags.while_running).await?;
    let answer = local_archive_answer(&reviewed, local)?;
    let reviewed = if let Some(answer) = answer {
        let choices = ReviewChoices {
            local_archive: Some(answer),
            ..Default::default()
        };
        replan(ctx, instance, reviewed, choices).await?
    } else {
        reviewed
    };
    finish_reviewed(ctx, instance, Change::Add, target, reviewed, flags, json).await
}

fn local_archive_answer(
    reviewed: &ReviewedPackPlan,
    args: &LocalArchiveFlags,
) -> anyhow::Result<Option<LocalArchiveChoice>> {
    if reviewed.preview().already_installed {
        if args.update_member.is_some() || args.new_member {
            anyhow::bail!(
                "This pack is already installed and does not ask --update-member or --new-member."
            );
        }
        return Ok(None);
    }
    let candidates = reviewed
        .preview()
        .decisions
        .iter()
        .find_map(|decision| match decision {
            Decision::LocalArchive { candidates, .. } => Some(candidates.as_slice()),
            _ => None,
        });
    match (&args.update_member, candidates) {
        (Some(Some(id)), Some(_)) => Ok(Some(LocalArchiveChoice::UpdateMember(id.clone()))),
        (Some(None), Some([member])) => Ok(Some(LocalArchiveChoice::UpdateMember(member.member_id.clone()))),
        (Some(None), Some(_)) => anyhow::bail!("Several local members have this name. Use --update-member=ID with an ID from `agora pack list`."),
        (Some(_), None) => anyhow::bail!("There is no local member with this pack's name to update."),
        (None, Some(_)) if args.new_member => Ok(Some(LocalArchiveChoice::NewMember)),
        (None, None) if args.new_member => anyhow::bail!("This pack add has no same-name local member to answer with --new-member."),
        (None, _) => Ok(None),
    }
}

async fn update(ctx: &Ctx, args: UpdateArgs, json: bool) -> anyhow::Result<()> {
    let change = Change::Update;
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
            change,
            target,
            operation,
            &args.change,
            json,
        )
        .await;
    }
    if args.members.len() == 1 && Path::new(&args.members[0]).is_file() {
        if args.release.is_some() {
            anyhow::bail!("--release requires a catalog member ID.");
        }
        // The form `agora pack update <INSTANCE> <MRPACK>` that the CLI
        // documented before merging existed: the archive is the instance's
        // pack, next release. Only the pack an instance was created from is its
        // base, so an instance with none takes the archive exactly as
        // `pack add` does: a merged member, with `pack add`'s same-name
        // question. MASTER_SPEC 34.4, owner decision 2026-12-04.
        let archive = PathBuf::from(&args.members[0]);
        return match base_member_of(ctx, &args.instance)? {
            Some(member) => {
                let target = archive.display().to_string();
                finish(
                    ctx,
                    &args.instance,
                    change,
                    target,
                    PackOperation::UpdateFromFile {
                        member_id: member,
                        archive,
                    },
                    &args.change,
                    json,
                )
                .await
            }
            None => {
                add_local(
                    ctx,
                    &args.instance,
                    archive,
                    false,
                    &args.local,
                    &args.change,
                    json,
                )
                .await
            }
        };
    }
    if args.local != LocalArchiveFlags::default() {
        anyhow::bail!("--update-member and --new-member require the older `pack update <INSTANCE> <MRPACK>` form.");
    }
    let target = if args.members.is_empty() {
        "every member".to_string()
    } else {
        format!("member(s) {}", args.members.join(", "))
    };
    let registry = provider_registry(ctx)?;
    let reviewed = PackService::new(ctx.clone())
        .with_allow_while_running(args.change.while_running)
        .plan_source_update(
            &args.instance,
            &registry,
            &args.members,
            args.allow_unverified,
            args.release,
        )
        .await
        .map_err(crate::cli_govniche::low_security_hint)?;
    finish_reviewed(
        ctx,
        &args.instance,
        change,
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
    allow_while_running: bool,
) -> anyhow::Result<ReviewedPackPlan> {
    let ctx = ctx.clone();
    let instance = instance.to_string();
    tokio::task::spawn_blocking(move || {
        PackService::new(ctx)
            .with_allow_while_running(allow_while_running)
            .plan(&instance, operation)
    })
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
    let reviewed = plan_operation(ctx, instance, operation, flags.while_running).await?;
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
    let pin_mismatch = if flags.migrate {
        Some(PinMismatchChoice::Migrate)
    } else if flags.adapt {
        Some(PinMismatchChoice::Adapt)
    } else {
        None
    };
    // The answer changes the artifacts and can expose different version and path choices.
    let pack_mods = pack_mod_answers(reviewed.preview(), flags)?;
    let runtime_choices =
        ReviewChoices {
            pin_mismatch,
            pack_mods,
            local_archive: reviewed.preview().decisions.iter().find_map(
                |decision| match decision {
                    Decision::LocalArchive { selected, .. } => selected.clone(),
                    _ => None,
                },
            ),
            ..Default::default()
        };
    let reviewed = if pin_mismatch.is_some() || !runtime_choices.pack_mods.is_empty() {
        replan(ctx, instance, reviewed, runtime_choices.clone()).await?
    } else {
        reviewed
    };
    let mut choices = choices_from(reviewed.preview(), flags)?;
    choices.pin_mismatch = pin_mismatch;
    choices.local_archive = runtime_choices.local_archive.clone();
    choices.pack_mods.clone_from(&runtime_choices.pack_mods);
    let reviewed = if choices == runtime_choices {
        reviewed
    } else {
        replan(ctx, instance, reviewed, choices).await?
    };
    let mut review = review_json(instance, change, &target, reviewed.preview());
    review["packs"] = serde_json::json!(reviewed.incoming_packs());
    if !reviewed.warnings().is_empty() {
        review["warnings"] = serde_json::json!(reviewed.warnings());
    }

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

    let outcome = apply(ctx, instance, reviewed, flags.undo_snapshot()).await?;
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
    undo_snapshot: Option<bool>,
) -> anyhow::Result<PackApplyOutcome> {
    let ctx = ctx.clone();
    let instance = instance.to_string();
    tokio::task::spawn_blocking(move || {
        PackService::new(ctx)
            .with_undo_snapshot(undo_snapshot)
            .apply(&reviewed)
    })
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

fn pack_mod_answers(
    plan: &Plan,
    flags: &ChangeFlags,
) -> anyhow::Result<std::collections::BTreeMap<String, bool>> {
    let mut answers = std::collections::BTreeMap::new();
    for (keys, include) in [(&flags.include_mod, true), (&flags.exclude_mod, false)] {
        for key in keys {
            if !plan.decisions.iter().any(|decision| matches!(decision, Decision::PackMod { key: offered, .. } if offered == key)) {
                anyhow::bail!("The review offers no optional or recommended mod with key '{key}'.");
            }
            if answers
                .insert(key.clone(), include)
                .is_some_and(|old| old != include)
            {
                anyhow::bail!("Choose either --include-mod or --exclude-mod for '{key}'.");
            }
        }
    }
    Ok(answers)
}

/// Turn the flags into the planner's own answers. Every value comes from the
/// review: an option a decision already offers, never a hash computed here.
fn choices_from(plan: &Plan, flags: &ChangeFlags) -> anyhow::Result<ReviewChoices> {
    let mut choices = ReviewChoices::default();
    for decision in &plan.decisions {
        match decision {
            Decision::Version {
                identity,
                installed,
                incoming,
                options,
                ..
            } if flags.take_pack || flags.keep_installed => {
                let side = if flags.take_pack {
                    incoming.clone().ok_or_else(|| anyhow::anyhow!(
                        "No single pack version was offered for {}. Review the versions or use --keep-installed.",
                        identity_label(identity)
                    ))?
                } else {
                    installed.clone()
                };
                if options.contains(&side) {
                    choices.versions.insert(identity.clone(), side);
                }
            }
            Decision::File {
                path,
                installed,
                incoming,
                ..
            } if flags.take_pack_files || flags.keep_mine => {
                let side = if flags.take_pack_files {
                    file_side(path, incoming)?
                } else {
                    installed.clone()
                };
                choices.files.insert(path.clone(), side);
            }
            Decision::PathCollision {
                path,
                incoming,
                default,
                ..
            } if flags.take_pack_files || flags.keep_mine => {
                let side = if flags.take_pack_files {
                    Some(incoming.clone().ok_or_else(|| {
                        anyhow::anyhow!("No single pack file was offered for '{path}'.")
                    })?)
                } else {
                    default.clone()
                };
                choices.paths.insert(path.clone(), side);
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
        path_answer(plan, &mut choices, key, take_theirs)?;
    }
    choices.same_mod = same_mod_answers(plan, &flags.same_mod)?;
    choices.apply_anyway = flags.allow_broken;
    Ok(choices)
}

fn file_side(path: &str, incoming: &Option<Option<String>>) -> anyhow::Result<Option<String>> {
    incoming
        .clone()
        .ok_or_else(|| anyhow::anyhow!("No single pack file was offered for '{path}'."))
}

fn path_answer(
    plan: &Plan,
    choices: &mut ReviewChoices,
    key: &str,
    take_theirs: bool,
) -> anyhow::Result<()> {
    use agora_game_api::game::fold_path_case;
    for decision in &plan.decisions {
        match decision {
            Decision::File {
                path,
                installed,
                incoming,
                ..
            } if fold_path_case(path) == fold_path_case(key) => {
                choices.files.insert(
                    path.clone(),
                    if take_theirs {
                        file_side(path, incoming)?
                    } else {
                        installed.clone()
                    },
                );
                return Ok(());
            }
            Decision::PathCollision {
                path,
                default,
                incoming,
                ..
            } if fold_path_case(path) == fold_path_case(key) => {
                let side = if take_theirs {
                    Some(incoming.clone().ok_or_else(|| {
                        anyhow::anyhow!("No single pack file was offered for '{path}'.")
                    })?)
                } else {
                    default.clone()
                };
                choices.paths.insert(path.clone(), side);
                return Ok(());
            }
            Decision::Version {
                identity,
                installed,
                incoming,
                ..
            } if matches!(
                identity, ContentIdentity::Project(project) | ContentIdentity::ProviderProject { project, .. }
                    if key.strip_prefix("mod:") == Some(project.as_str())
            ) =>
            {
                choices.versions.insert(
                    identity.clone(),
                    if take_theirs {
                        file_side(key, incoming)?
                    } else {
                        installed.clone()
                    },
                );
                return Ok(());
            }
            _ => {}
        }
    }
    anyhow::bail!(
        "'{key}' is not a conflict in this pack change. Check the paths the review lists."
    )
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
    for pack in reviewed.incoming_packs() {
        if let Some(version) = pack.version {
            println!("  {} ({version})", pack.name);
        } else {
            println!("  {}", pack.name);
        }
    }
    if plan.already_installed {
        println!("This pack is already installed at this revision; nothing would change.");
        return;
    }
    print_changes(plan);
    print_versions(plan);
    print_files(plan);
    print_same_mod(plan);
    for decision in &plan.decisions {
        if let Decision::PackMod {
            key,
            default,
            selected,
            ..
        } = decision
        {
            let status = if *default { "recommended" } else { "optional" };
            let action = if *selected { "include" } else { "exclude" };
            println!("  {key} ({status}) — {action}. Choose with --include-mod or --exclude-mod.");
        }
        if let Decision::LocalArchive {
            candidates,
            selected,
        } = decision
        {
            for member in candidates {
                println!(
                    "  Is this a newer version of '{}' ({})?",
                    member.name, member.member_id
                );
            }
            match selected {
                Some(LocalArchiveChoice::UpdateMember(id)) => println!("  Update member {id}."),
                Some(LocalArchiveChoice::NewMember) => println!("  Add a new member."),
                None => {}
            }
        }
        if let Decision::PackPinMismatch {
            members, selected, ..
        } = decision
        {
            let names = members
                .iter()
                .map(|member| member.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let answer = match selected {
                Some(PinMismatchChoice::Migrate) => "Migrate the instance to the pack's pins",
                Some(PinMismatchChoice::Adapt) => "Adapt the pack to the instance's pins",
                None => "Choose how to resolve the pack's pins",
            };
            println!("Runtime for {names}: {answer}.");
        }
    }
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

/// What the plan, as answered so far, adds, updates and removes, one path per line.
fn print_changes(plan: &Plan) {
    let counted = |kind: ChangeKind| plan.changes.iter().filter(|c| c.kind == kind).count();
    println!(
        "Files: {} added, {} updated, {} removed.",
        counted(ChangeKind::Added),
        counted(ChangeKind::Updated),
        counted(ChangeKind::Removed)
    );
    for change in &plan.changes {
        println!("  {} {}", change.kind.as_str(), change.path);
    }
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
            ..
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
                ..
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
        Issue::NothingSelected { pack_name } => format!("Nothing selected from {pack_name}."),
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
            "[PIN] member {member_id} is pinned to {expected}, but the instance has {}.",
            actual.as_deref().unwrap_or("something else")
        ),
        Issue::AdaptationUnavailable { member_id, path, reason } => {
            format!("[UNAVAILABLE] {path} from member {member_id} will be skipped. {reason}")
        }
        Issue::AdaptationUnknown { member_id, path, reason } => {
            format!("[UNKNOWN] {path} from member {member_id}. {reason}")
        }
        Issue::MigrationBlocker { reason, .. } => format!("[MIGRATION] {reason}"),
        Issue::MigrationUnavailable { reason } => format!("[MIGRATION] {reason}"),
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
        Issue::UnverifiableIncompatibility { path, incompatible } => format!(
            "[UNKNOWN] {path} says it breaks some versions of '{incompatible}', and Agora cannot tell whether the installed one is among them."
        ),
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
    let mut incoming_pins = std::collections::BTreeSet::new();
    let allow_anyway = plan
        .decisions
        .iter()
        .any(|decision| matches!(decision, Decision::ApplyAnyway { selected: true }));
    for decision in &plan.decisions {
        if matches!(decision, Decision::LocalArchive { selected: None, .. }) {
            lines.push("[QUESTION] Is this a newer version of an installed local pack? Answer --update-member (or --update-member=ID) or --new-member.".into());
        }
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
        if let Decision::PackPinMismatch {
            members,
            migrate_unavailable,
            selected: None,
            ..
        } = decision
        {
            incoming_pins.extend(members.iter().map(|member| member.member_id.as_str()));
            lines.push(match migrate_unavailable {
                Some(reason) => format!("[QUESTION] {reason} Use --adapt to resolve the pack's mods for the instance's pins."),
                None => "[QUESTION] Use --migrate to move the instance to the pack's pins, or --adapt to resolve the pack's mods for the instance's pins.".into(),
            });
        }
    }
    for issue in &plan.issues {
        match issue {
            Issue::RequiredDependency { .. }
            | Issue::DeclaredIncompatibility { .. }
            | Issue::MigrationBlocker { .. }
            | Issue::PackPinNotMet { path: Some(_), .. }
                if !allow_anyway =>
            {
                lines.push(format!(
                    "{} Apply anyway with --allow-broken.",
                    issue_line(issue)
                ));
            }
            Issue::PackPinNotMet {
                member_id,
                path: None,
                ..
            } if incoming_pins.contains(member_id.as_str()) => {}
            Issue::PackPinNotMet { path: None, .. } if !allow_anyway => {
                lines.push(format!(
                    "{} Apply anyway with --allow-broken.",
                    issue_line(issue)
                ));
            }
            Issue::MissingBytes { .. } | Issue::MissingOverride { .. } => {
                lines.push(format!(
                    "{} No flag applies this change; it is refused.",
                    issue_line(issue)
                ));
            }
            Issue::NothingSelected { .. } => {
                lines.push(format!(
                    "{} Choose content with --include-mod.",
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
        "changes": plan
            .changes
            .iter()
            .map(|change| serde_json::json!({ "path": change.path, "change": change.kind.as_str() }))
            .collect::<Vec<_>>(),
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
            installed,
            incoming,
        } => serde_json::json!({
            "kind": "version",
            "identity": identity,
            "reason": version_reason(*reason),
            "options": options,
            "default": default,
            "selected": selected,
            "installed": installed,
            "incoming": incoming,
            "incomingAvailable": incoming.is_some(),
        }),
        Decision::File {
            path,
            reason,
            options,
            default,
            selected,
            installed,
            incoming,
        } => serde_json::json!({
            "kind": "file",
            "path": path,
            "reason": reason.as_str(),
            "options": options,
            "default": default,
            "selected": selected,
            "installed": installed,
            "incoming": incoming,
            "incomingAvailable": incoming.is_some(),
        }),
        Decision::PathCollision {
            path,
            options,
            default,
            selected,
            incoming,
        } => serde_json::json!({
            "kind": "path_collision",
            "path": path,
            "options": options
                .iter()
                .map(|option| option.as_ref().map(path_version_json))
                .collect::<Vec<_>>(),
            "default": default.as_ref().map(path_version_json),
            "selected": selected.as_ref().map(path_version_json),
            "incoming": incoming.as_ref().map(path_version_json),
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
        Decision::LocalArchive {
            candidates,
            selected,
        } => serde_json::json!({
            "kind": "local_archive",
            "members": candidates,
            "default": null,
            "selected": selected,
        }),
        Decision::PackMod {
            key,
            mod_id,
            default,
            selected,
        } => serde_json::json!({
            "kind": "pack_mod",
            "key": key,
            "modId": mod_id,
            "default": default,
            "selected": selected,
        }),
        Decision::PackPinMismatch {
            members,
            instance,
            migrate_unavailable,
            selected,
        } => {
            let options = if migrate_unavailable.is_some() {
                vec![PinMismatchChoice::Adapt]
            } else {
                vec![PinMismatchChoice::Migrate, PinMismatchChoice::Adapt]
            };
            serde_json::json!({
                "kind": "pack_pin_mismatch",
                "members": members,
                "instance": instance,
                "options": options,
                "migrateUnavailable": migrate_unavailable,
                "selected": selected,
            })
        }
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
        Issue::NothingSelected { pack_name } => serde_json::json!({
            "kind": "nothing_selected", "pack_name": pack_name,
        }),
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
        Issue::AdaptationUnavailable {
            member_id,
            path,
            reason,
        } => serde_json::json!({
            "kind": "adaptation_unavailable", "memberId": member_id, "path": path, "reason": reason,
        }),
        Issue::AdaptationUnknown {
            member_id,
            path,
            reason,
        } => serde_json::json!({
            "kind": "adaptation_unknown", "memberId": member_id, "path": path, "reason": reason,
        }),
        Issue::MigrationBlocker { path, reason } => serde_json::json!({
            "kind": "migration_blocker", "path": path, "reason": reason,
        }),
        Issue::MigrationUnavailable { reason } => serde_json::json!({
            "kind": "migration_unavailable", "reason": reason,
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
        Issue::UnverifiableIncompatibility { path, incompatible } => serde_json::json!({
            "kind": "unverifiable_incompatibility",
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
