//! The way out of an instance's interrupted change (MASTER_SPEC §32.11), and the refusal that
//! needs it: an instance whose change recovery cannot settle refuses every later change until a
//! person decides, and deciding never deletes anything.
//!
//! Written before the code.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ctx::Ctx;
use crate::error_code::ErrorCode;
use crate::instance_recovery::{pending, resolve, PendingKind};
use crate::instance_runtime::{may_mutate, InstanceGuard, MayMutate};
use crate::lock_manager::LockResource;
use crate::staged_apply::{self, new_instance};

const ID: &str = "stuck";

fn fixture() -> (tempfile::TempDir, Ctx, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::for_testing(dir.path().join("app"));
    crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let root = ctx.paths.instance_dir(ID).unwrap();
    fs::create_dir_all(root.join("mods")).unwrap();
    fs::write(root.join("mods/kept.jar"), b"the user's mod").unwrap();
    (dir, ctx, root)
}

/// Every file under `root`, by its `/` path, with its bytes. The snapshot bookkeeping
/// (`.agora_snapshots`), which records that the instance changed, does not count.
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path == root.join(".agora_snapshots") {
                continue;
            }
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                folders.push(path);
            } else {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(name, fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// A stage recovery cannot judge: a folder holding files but no journal, so nothing says what
/// they were for.
fn stuck_stage(root: &Path) -> PathBuf {
    let folder = staged_apply::stage_root(root).join("op-without-journal");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("half-made.jar"), b"agora's half-made file").unwrap();
    folder
}

fn refusal_code(answer: MayMutate) -> Option<String> {
    match answer {
        MayMutate::Yes(_) => None,
        MayMutate::Busy { error, .. } | MayMutate::CantTell { error } => Some(error.code()),
    }
}

// ---------------------------------------------------------------------------
// 1. The refusal (review A2 / R2)
// ---------------------------------------------------------------------------

#[test]
fn an_instance_with_a_change_that_needs_a_hand_refuses_every_writer() {
    let (_dir, ctx, root) = fixture();
    stuck_stage(&root);

    let code = refusal_code(may_mutate(&ctx, ID, "a later change"));

    assert_eq!(
        code.as_deref(),
        Some(ErrorCode::InstanceNeedsAttention.as_str()),
        "a writer is refused while an interrupted change is unresolved"
    );
    let error = InstanceGuard::for_mutation(&ctx, ID, "a later change").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Open the instance and try again"),
        "the refusal names the way out: {error}"
    );
    assert!(
        !error.to_string().contains("agora "),
        "the refusal names no command, since the desktop has none: {error}"
    );
}

#[test]
fn an_instance_whose_change_settles_is_not_refused() {
    let (_dir, ctx, root) = fixture();
    // A stage left right after `begin`: empty, nothing is anyone's, so the guard settles it.
    fs::create_dir_all(staged_apply::stage_root(&root).join("op-empty")).unwrap();

    assert!(matches!(
        may_mutate(&ctx, ID, "a later change"),
        MayMutate::Yes(_)
    ));
}

// ---------------------------------------------------------------------------
// 2. Finding what is left, read-only
// ---------------------------------------------------------------------------

#[test]
fn pending_names_a_stuck_stage_and_changes_nothing() {
    let (_dir, ctx, root) = fixture();
    stuck_stage(&root);
    let before = tree(&root);

    let found = pending(&ctx, ID).unwrap();

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, PendingKind::StagedApply);
    assert_eq!(tree(&root), before, "asking changes nothing");
}

#[test]
fn pending_is_empty_for_an_ordinary_instance() {
    let (_dir, ctx, _root) = fixture();
    assert!(pending(&ctx, ID).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 3. Resolving: settle first, set aside only when asked, delete nothing
// ---------------------------------------------------------------------------

#[test]
fn resolving_without_keep_aside_reports_the_reason_and_changes_nothing() {
    let (_dir, ctx, root) = fixture();
    stuck_stage(&root);
    let before = tree(&root);

    let resolution = resolve(&ctx, ID, false).unwrap();

    assert!(resolution.busy.is_none());
    assert_eq!(resolution.unresolved.len(), 1, "{resolution:?}");
    assert!(
        resolution.unresolved[0].reason.contains("no journal"),
        "the reason is recovery's own: {:?}",
        resolution.unresolved[0].reason
    );
    assert!(resolution.kept_at.is_empty());
    assert_eq!(tree(&root), before, "nothing was moved or deleted");
}

#[test]
fn keeping_aside_moves_the_stage_inside_the_instance_and_deletes_nothing() {
    let (_dir, ctx, root) = fixture();
    stuck_stage(&root);
    let mut before: Vec<Vec<u8>> = tree(&root).into_values().collect();
    before.sort();

    let resolution = resolve(&ctx, ID, true).unwrap();

    assert!(resolution.unresolved.is_empty(), "{resolution:?}");
    assert_eq!(resolution.kept_at.len(), 1, "{resolution:?}");
    let kept = PathBuf::from(&resolution.kept_at[0]);
    assert!(
        kept.starts_with(root.join(".agora").join("moved-aside")),
        "kept inside the instance's own aside folder: {}",
        kept.display()
    );
    assert_eq!(
        fs::read(kept.join("op-without-journal/half-made.jar")).unwrap(),
        b"agora's half-made file"
    );
    assert!(!staged_apply::stage_root(&root).exists());
    let mut after: Vec<Vec<u8>> = tree(&root).into_values().collect();
    after.sort();
    assert_eq!(after, before, "every byte is still in the instance");
    assert!(
        matches!(may_mutate(&ctx, ID, "a later change"), MayMutate::Yes(_)),
        "the instance can be changed again"
    );
}

#[test]
fn keeping_aside_twice_never_overwrites_the_first_copy() {
    let (_dir, ctx, root) = fixture();
    stuck_stage(&root);
    let first = resolve(&ctx, ID, true).unwrap().kept_at.remove(0);
    stuck_stage(&root);
    let second = resolve(&ctx, ID, true).unwrap().kept_at.remove(0);

    assert_ne!(first, second);
    assert!(PathBuf::from(&first)
        .join("op-without-journal/half-made.jar")
        .exists());
    assert!(PathBuf::from(&second)
        .join("op-without-journal/half-made.jar")
        .exists());
}

#[test]
fn an_instance_someone_is_changing_is_left_alone() {
    let (_dir, ctx, root) = fixture();
    stuck_stage(&root);
    let before = tree(&root);
    let _held = ctx
        .lock_manager
        .acquire(LockResource::Instance(ID.into()), "another writer")
        .unwrap();

    let resolution = resolve(&ctx, ID, true).unwrap();

    assert!(resolution.busy.is_some(), "{resolution:?}");
    assert!(resolution.kept_at.is_empty());
    assert_eq!(tree(&root), before);
}

#[test]
fn a_stage_folder_that_is_a_link_is_never_followed() {
    let (dir, ctx, root) = fixture();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("someone-elses.txt"), b"not agora's").unwrap();
    assert!(
        link_dir(&elsewhere, &staged_apply::stage_root(&root)),
        "this process cannot create a folder link, so the check must not be skipped silently"
    );

    let result = resolve(&ctx, ID, true);

    assert!(
        result.as_ref().map_or(true, |done| done.kept_at.is_empty()),
        "a linked stage is never moved: {result:?}"
    );
    assert_eq!(
        fs::read(elsewhere.join("someone-elses.txt")).unwrap(),
        b"not agora's"
    );
    assert!(fs::symlink_metadata(staged_apply::stage_root(&root)).is_ok());
}

#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[test]
fn resolving_settles_a_change_the_evidence_now_decides() {
    let (_dir, ctx, root) = fixture();
    // A stage holding only its own marker: a crash inside `begin`, nothing was changed for it.
    let folder = staged_apply::stage_root(&root).join("op-marker-only");
    crate::recovery::write_marker(&folder.join(".owner.json"), "op-marker-only").unwrap();

    let resolution = resolve(&ctx, ID, false).unwrap();

    assert!(resolution.unresolved.is_empty(), "{resolution:?}");
    assert!(resolution.kept_at.is_empty());
    assert!(pending(&ctx, ID).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 4. A new instance's publication record
// ---------------------------------------------------------------------------

/// A folder holding a publication record that names another folder (copied in by hand, say):
/// recovery cannot tell it is its own.
fn copied_record(ctx: &Ctx) -> PathBuf {
    let instances = ctx.paths.instances_root();
    let staging = instances.join(".agora-import-new-x");
    new_instance::begin(&staging, "new", &instances.join("new")).unwrap();
    let folder = instances.join("other");
    fs::create_dir_all(folder.join("saves")).unwrap();
    fs::write(folder.join("saves/world.dat"), b"a world").unwrap();
    fs::copy(
        staging.join(new_instance::JOURNAL),
        folder.join(new_instance::JOURNAL),
    )
    .unwrap();
    folder
}

#[test]
fn a_publication_record_that_needs_a_hand_is_kept_aside_and_the_folder_kept() {
    let (_dir, ctx, _root) = fixture();
    let folder = copied_record(&ctx);

    let found = pending(&ctx, "other").unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, PendingKind::NewInstance);

    let asked = resolve(&ctx, "other", false).unwrap();
    assert_eq!(asked.unresolved.len(), 1, "{asked:?}");
    assert!(folder.join(new_instance::JOURNAL).exists());

    let resolution = resolve(&ctx, "other", true).unwrap();

    assert!(resolution.unresolved.is_empty(), "{resolution:?}");
    assert!(!folder.join(new_instance::JOURNAL).exists());
    assert_eq!(
        fs::read(folder.join("saves/world.dat")).unwrap(),
        b"a world"
    );
    let kept = PathBuf::from(&resolution.kept_at[0]);
    assert!(
        kept.join(new_instance::JOURNAL).exists(),
        "{}",
        kept.display()
    );
    assert!(pending(&ctx, "other").unwrap().is_empty());
}

#[test]
fn a_folder_name_that_is_not_one_component_is_refused() {
    let (_dir, ctx, _root) = fixture();
    assert!(resolve(&ctx, "../outside", true).is_err());
    assert!(pending(&ctx, "a/b").is_err());
}

// ---------------------------------------------------------------------------
// 5. One admission: nothing is settled or moved under a running game (review A1, B)
// ---------------------------------------------------------------------------

/// Publish a live runtime lease for `id`, the way another Agora running the game does.
fn run_the_game(ctx: &Ctx, id: &str) {
    let generation = crate::instance_runtime::publish_starting(&ctx.paths, id).unwrap();
    let me = crate::process_identity::capture_self().unwrap();
    crate::instance_runtime::publish_running(&ctx.paths, id, &generation, me).unwrap();
}

#[test]
fn resolving_a_stage_while_its_game_runs_is_busy_and_moves_nothing() {
    for keep_aside in [false, true] {
        for settleable in [false, true] {
            let (_dir, ctx, root) = fixture();
            if settleable {
                // A stage recovery would clear at once (a crash inside `begin`).
                let folder = staged_apply::stage_root(&root).join("op-marker-only");
                crate::recovery::write_marker(&folder.join(".owner.json"), "op-marker-only")
                    .unwrap();
            } else {
                stuck_stage(&root);
            }
            run_the_game(&ctx, ID);
            let before = tree(&root);
            let case = format!("keep_aside {keep_aside}, settleable {settleable}");

            let resolution = resolve(&ctx, ID, keep_aside).unwrap();

            assert!(resolution.busy.is_some(), "{case}: {resolution:?}");
            assert!(
                resolution.settled.is_empty() && resolution.kept_at.is_empty(),
                "{case}: {resolution:?}"
            );
            assert_eq!(tree(&root), before, "{case}: nothing moved");
            assert!(staged_apply::stage_root(&root).is_dir(), "{case}");
        }
    }
}

/// A folder holding a publication record recovery cannot settle (one naming another instance)
/// is refused to every writer, as `pending` and the banner say it needs attention (review B).
#[test]
fn a_publication_record_that_needs_a_hand_refuses_every_writer() {
    let (_dir, ctx, _root) = fixture();
    let folder = copied_record(&ctx);
    let before = tree(&folder);

    let refused = InstanceGuard::for_mutation(&ctx, "other", "a later change").unwrap_err();
    assert_eq!(
        refused.code(),
        ErrorCode::InstanceNeedsAttention.as_str(),
        "{refused}"
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let refused = runtime
        .block_on(InstanceGuard::for_mutation_async(
            &ctx,
            "other",
            "a later change",
        ))
        .unwrap_err();
    assert_eq!(
        refused.code(),
        ErrorCode::InstanceNeedsAttention.as_str(),
        "{refused}"
    );
    assert_eq!(tree(&folder), before, "the record and the folder are kept");
}

/// R1: when whether the game runs cannot be told (here the launch record cannot be read), resolve
/// says exactly that, not that someone is busy with the instance, and moves nothing.
#[test]
fn resolving_while_the_launch_record_cannot_be_read_is_cant_tell_not_busy() {
    for keep_aside in [false, true] {
        let (_dir, ctx, root) = fixture();
        stuck_stage(&root);
        // A folder where the launch record goes: it exists, and it cannot be read as one.
        let lease = ctx
            .paths
            .instance_lock(ID)
            .unwrap()
            .with_extension("runtime.json");
        fs::create_dir_all(&lease).unwrap();
        let before = tree(&root);

        let resolution = resolve(&ctx, ID, keep_aside).unwrap();

        assert!(resolution.busy.is_none(), "{keep_aside}: {resolution:?}");
        assert!(
            resolution.cant_tell.is_some(),
            "{keep_aside}: {resolution:?}"
        );
        assert!(resolution.settled.is_empty() && resolution.kept_at.is_empty());
        assert_eq!(tree(&root), before, "{keep_aside}: nothing moved");
    }
}
