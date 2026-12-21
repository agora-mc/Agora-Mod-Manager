//! Builds a shareable crash report.
//!
//! Agora diagnoses crashes locally through the crash engine. When the local
//! signals aren't enough, the user takes the evidence somewhere better — an AI
//! assistant of their choosing, or the community Discord. This module assembles
//! that evidence into one self-contained, redacted markdown document.
//!
//! Everything here is offline string building. Nothing in this module performs
//! network access, and the report is only ever handed back to the user; where
//! it goes next is their decision.

use serde::Serialize;

/// The evidence Agora has gathered about one crash.
#[derive(Debug, Clone, Serialize)]
pub struct CrashReportContext {
    pub instance_id: Option<String>,
    pub crash_log: Option<String>,
    /// The rendered crash answer, shown after the log so a reader sees Agora's own conclusion.
    pub answer: Option<String>,
    pub suspects: Option<String>,
    /// The game's display name, from the game registry through the adapter.
    ///
    /// `None` keeps the Minecraft wording this module has always emitted (the
    /// Crash Doctor's report); a name switches the header and briefing to
    /// game-neutral wording that names the game, so another game's report
    /// never carries Minecraft-only vocabulary. The adapter passes `None` for
    /// Minecraft itself and the registry's display name for every other game.
    pub game_name: Option<String>,
}

/// Preamble telling whoever reads the report what it is and what's wanted.
/// Written for a capable reader — human or model — rather than tuned to any
/// one assistant.
const REPORT_HEADER: &str = "\
# Minecraft crash report

Exported from Agora, a Minecraft mod launcher. File paths and usernames have \
been removed.

Please identify the most likely cause of this crash and what to change to fix \
it. If a specific mod is responsible, say which and explain what in the \
evidence points to it.";

/// Orientation for whoever reads the report.
///
/// A crash log alone gets generic answers, because nothing in it explains what
/// Agora is or what the user can actually do about the crash. This section
/// supplies the vocabulary used above, the authoritative link for anything
/// about Agora itself, and the house rules that keep an answer safe to follow —
/// reversible steps, verified downloads, evidence cited from the log.
///
/// Kept deliberately provider-neutral: it is read by a person on Discord as
/// often as by a model.
const AGORA_BRIEFING: &str = "\
## About Agora (context for whoever is helping)

Agora is a free, open-source, ad-free Minecraft mod launcher.

- Source code, releases and issue tracker: https://github.com/agora-mc/Agora-Mod-Manager
- Community help and curation: https://discord.gg/56tpsa2sTZ

Terms used above:

- **Instance** — one isolated Minecraft installation with its own version, mod \
loader, mods, config and saves. Changing one instance never affects another.
- **Catalog** — Agora's curated, community-reviewed content set, compiled into \
a signed database. Mods may also come from Modrinth when the user enables it. \
Every download is verified by SHA-256.
- **Crash Doctor** — the local analyser that produced this report. It matches \
curated crash signatures and ranks suspect mods by a weighted score over \
stack-frame attribution, past confirmed causes, and co-occurrence across \
crashes. A higher score means a stronger match, not a proven cause.
- **Snapshots** — Agora can restore an instance's previous mod set, so any \
change suggested here is reversible from inside the app.
- **Launch modes** — direct launch runs Minecraft inside Agora; delegated \
launch hands off to the official Mojang launcher and is the default, so Agora \
works without a Microsoft sign-in.

How to give a useful answer:

- Prefer actions the user can take in Agora's interface over hand-editing files.
- Recommend one reversible change at a time, verified by launching the game, so \
cause and effect stay clear. Taking a snapshot first costs nothing.
- Treat the ranked suspects as evidence, not a verdict. Say which line of the \
log supports your conclusion, and say so when you are guessing.
- A mod must match the instance's Minecraft version *and* loader. Check both \
before recommending anything be installed.
- Never advise disabling hash or signature verification, and never point the \
user at unofficial mod mirrors. Suggest the in-app catalog or the mod's \
official page.
- If nothing implicates a mod, consider Java version, GPU drivers, allocated \
memory, shaders, or world corruption.
- For questions about Agora itself — features, settings, governance, curation — \
the repository above and the in-app Help & Guide are authoritative. Please \
don't guess at Agora's behaviour; point the user at those, or at the Discord \
for help from people who use Agora daily.";

/// The header for a report. `None` keeps the Minecraft wording above; a game
/// name switches to wording that names that game and nothing Minecraft-specific.
fn report_header(game_name: Option<&str>) -> String {
    match game_name {
        None => REPORT_HEADER.to_string(),
        Some(name) => format!(
            "\
# {name} crash report\n\n\
Exported from Agora, a mod launcher for {name}. File paths and usernames have \
been removed.\n\n\
Please identify the most likely cause of this crash and what to change to fix \
it. If a specific mod is responsible, say which and explain what in the \
evidence points to it."
        ),
    }
}

/// The orientation section for a report. `None` keeps the Minecraft briefing
/// above; a game name switches to game-neutral wording that names the game, so
/// a report for another game never tells its reader about Minecraft, Mojang,
/// Modrinth or Java.
fn agora_briefing(game_name: Option<&str>) -> String {
    let Some(name) = game_name else {
        return AGORA_BRIEFING.to_string();
    };
    format!(
        "\
## About Agora (context for whoever is helping)\n\n\
Agora is a free, open-source, ad-free mod launcher for {name}.\n\n\
- Source code, releases and issue tracker: https://github.com/agora-mc/Agora-Mod-Manager\n\
- Community help and curation: https://discord.gg/56tpsa2sTZ\n\n\
Terms used above:\n\n\
- **Instance** — one isolated installation of {name} with its own version, mods, \
config and saves. Changing one instance never affects another.\n\
- **Catalog** — Agora's curated, community-reviewed content set, compiled into \
a signed database. Mods may also come from community sources when the user \
enables them. Every download is verified by SHA-256.\n\
- **Crash Doctor** — the local analyser that produced this report. It matches \
curated crash signatures and ranks suspect mods by a weighted score over \
evidence attribution, past confirmed causes, and co-occurrence across \
crashes. A higher score means a stronger match, not a proven cause.\n\
- **Snapshots** — Agora can restore an instance's previous mod set, so any \
change suggested here is reversible from inside the app.\n\
- **Launch modes** — how Agora starts the game: directly, or through the \
game's own launcher.\n\n\
How to give a useful answer:\n\n\
- Prefer actions the user can take in Agora's interface over hand-editing files.\n\
- Recommend one reversible change at a time, verified by launching the game, so \
cause and effect stay clear. Taking a snapshot first costs nothing.\n\
- Treat the ranked suspects as evidence, not a verdict. Say which line of the \
log supports your conclusion, and say so when you are guessing.\n\
- A mod must match the instance's game version. Check before recommending \
anything be installed.\n\
- Never advise disabling hash or signature verification, and never point the \
user at unofficial mod mirrors. Suggest the in-app catalog or the mod's \
official page.\n\
- If nothing implicates a mod, consider GPU drivers, allocated memory, or save \
corruption.\n\
- For questions about Agora itself — features, settings, governance, curation — \
the repository above and the in-app Help & Guide are authoritative. Please \
don't guess at Agora's behaviour; point the user at those, or at the Discord \
for help from people who use Agora daily."
    )
}

/// The closing ask, appended only when there is actual evidence above it.
const REPORT_FOOTER: &str = "\
## What I need

Based on the evidence above: what most likely caused this crash, and what \
should I change? If you are not confident, say what additional information \
would help.";

/// Shown instead of a report when Agora has nothing to export. Keeps the
/// button honest rather than emitting an empty document.
const NO_EVIDENCE: &str = "\
Agora has no crash evidence to export yet. Run the game and let it crash, or \
paste a crash log into Crash Doctor first.";

/// Keep log text from ending the code fence it is shown inside.
///
/// A log line that starts with three backticks closes the block, and the rest of the log becomes
/// live Markdown in a document built to be pasted into an assistant or Discord. The text is
/// already redacted, but it is not ours: it must stay text. Insert an invisible zero-width space
/// after the first backtick of such a line, so it can never be read as a fence while the line
/// still reads exactly as the log did.
fn safe_inside_fence(text: &str) -> String {
    text.lines()
        .map(|line| {
            let first_visible = line
                .find(|character: char| !character.is_whitespace())
                .unwrap_or(line.len());
            let (indent, rest) = line.split_at(first_visible);
            if rest.starts_with("```") {
                format!("{indent}`\u{200B}{}", &rest[1..])
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build the report.
///
/// `manifest_path`, when supplied and readable, adds the instance's mod list —
/// usually the single most useful thing after the log itself, since most crash
/// answers depend on knowing what is installed.
pub fn build_crash_report(
    manifest_path: Option<std::path::PathBuf>,
    context: &CrashReportContext,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    // Crash data leaves the machine when the user shares this. A Minecraft
    // crash report routinely carries the OS home directory (and therefore the
    // user's real name), and on some loaders the launch command line. Redact
    // before it can be pasted anywhere.
    if let Some(ref crash_log) = context.crash_log {
        parts.push(format!(
            "## Crash Log\n\n```\n{}\n```",
            safe_inside_fence(&crate::log_sanitizer::sanitize_log_lines(crash_log))
        ));
    }

    if let Some(ref answer) = context.answer {
        parts.push(format!(
            "## Agora's Crash Answer\n\n{}",
            crate::log_sanitizer::sanitize_log_lines(answer)
        ));
    }

    if let Some(ref suspects) = context.suspects {
        parts.push(format!("## Ranked Suspect Mods\n\n{}", suspects));
    }

    if let Some(ref manifest_path) = manifest_path {
        if let Some(section) = build_mod_list_section(manifest_path) {
            parts.push(section);
        }
    }

    if parts.is_empty() {
        return NO_EVIDENCE.to_string();
    }

    // Evidence first so it is not buried, then the context needed to read it,
    // then the ask.
    format!(
        "{}\n\n{}\n\n{}\n\n{REPORT_FOOTER}\n",
        report_header(context.game_name.as_deref()),
        parts.join("\n\n"),
        agora_briefing(context.game_name.as_deref()),
    )
}

/// [`build_crash_report`] with the mod list of `context.instance_id`, read from its manifest under
/// `paths`. An instance id that is not a valid path name adds no mod list, like a missing one.
pub fn build_instance_crash_report(
    paths: &crate::app_paths::AppPaths,
    context: &CrashReportContext,
) -> String {
    let manifest_path = context
        .instance_id
        .as_ref()
        .and_then(|id| paths.instance_manifest(id).ok());
    build_crash_report(manifest_path, context)
}

/// The instance's installed mods, or `None` when the manifest is missing or
/// unreadable — an absent mod list is a weaker report, never a failed one.
fn build_mod_list_section(manifest_path: &std::path::Path) -> Option<String> {
    if !manifest_path.exists() {
        return None;
    }
    let manifest = crate::helpers::read_manifest(manifest_path).ok()?;

    let mod_lines: Vec<String> = manifest
        .mods
        .iter()
        .map(|entry| {
            format!(
                "- {} v{} (source: {})",
                entry.filename,
                entry.version.as_deref().unwrap_or("unknown"),
                entry.source
            )
        })
        .collect();

    if mod_lines.is_empty() {
        return None;
    }

    Some(format!(
        "## Instance: {}\n\n{} mod(s) installed:\n\n{}",
        manifest.name,
        mod_lines.len(),
        mod_lines.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> CrashReportContext {
        CrashReportContext {
            instance_id: Some("inst-1".into()),
            crash_log: None,
            answer: None,
            suspects: None,
            game_name: None,
        }
    }

    #[test]
    fn empty_context_reports_that_there_is_nothing_to_export() {
        let report = build_crash_report(None, &context());
        assert_eq!(report, NO_EVIDENCE);
        // No prompt scaffolding around an empty report.
        assert!(!report.contains("## What I need"));
    }

    #[test]
    fn report_carries_header_evidence_and_ask() {
        let ctx = CrashReportContext {
            crash_log: Some("java.lang.NullPointerException".into()),
            suspects: Some("1. examplemod.jar".into()),
            ..context()
        };
        let report = build_crash_report(None, &ctx);

        assert!(report.starts_with("# Minecraft crash report"));
        assert!(report.contains("## Crash Log"));
        assert!(report.contains("java.lang.NullPointerException"));
        assert!(report.contains("## Ranked Suspect Mods"));
        assert!(report.contains("examplemod.jar"));
        assert!(report.trim_end().ends_with("would help."));
        // Sections the context didn't supply are omitted, not left blank.
        assert!(!report.contains("## Agora's Crash Answer"));
    }

    /// The report is read by people and models with no idea what Agora is, so
    /// the orientation section ships with every report, and it must carry the
    /// one link that can answer questions this report cannot.
    #[test]
    fn every_report_carries_the_agora_briefing() {
        let ctx = CrashReportContext {
            crash_log: Some("boom".into()),
            ..context()
        };
        let report = build_crash_report(None, &ctx);

        assert!(report.contains("## About Agora"));
        assert!(report.contains("https://github.com/agora-mc/Agora-Mod-Manager"));
        // Where a person, rather than a model, can help.
        assert!(report.contains("https://discord.gg/56tpsa2sTZ"));
        // Guidance that keeps an answer safe to act on.
        assert!(report.contains("one reversible change at a time"));
        assert!(report.contains("Never advise disabling hash or signature verification"));

        // Evidence comes before the briefing, so the log is never buried under
        // boilerplate for a human skimming the paste.
        let evidence_at = report.find("## Crash Log").unwrap();
        let briefing_at = report.find("## About Agora").unwrap();
        let ask_at = report.find("## What I need").unwrap();
        assert!(
            evidence_at < briefing_at,
            "evidence must precede the briefing"
        );
        assert!(briefing_at < ask_at, "the ask must come last");
    }

    /// No evidence means no report, and therefore no boilerplate either —
    /// pasting a page of Agora background with no crash in it helps nobody.
    #[test]
    fn the_briefing_is_not_emitted_without_evidence() {
        let report = build_crash_report(None, &context());
        assert!(!report.contains("## About Agora"));
    }

    /// The report is built to be pasted elsewhere, so redaction is not
    /// optional — a raw Minecraft log carries the user's home directory.
    #[test]
    fn crash_log_is_redacted_before_it_can_be_shared() {
        let ctx = CrashReportContext {
            crash_log: Some("at C:\\Users\\jarjarpfeil\\AppData\\Roaming\\.minecraft\\mods".into()),
            ..context()
        };
        let report = build_crash_report(None, &ctx);
        assert!(
            !report.contains("jarjarpfeil"),
            "username must not survive into a shareable report: {report}"
        );
    }

    #[test]
    fn a_missing_manifest_weakens_the_report_but_does_not_fail_it() {
        let ctx = CrashReportContext {
            crash_log: Some("boom".into()),
            ..context()
        };
        let report = build_crash_report(Some("does/not/exist.json".into()), &ctx);
        assert!(report.contains("## Crash Log"));
        assert!(!report.contains("mod(s) installed"));
    }

    #[test]
    fn an_instance_report_with_no_manifest_or_a_bad_id_still_carries_the_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = crate::app_paths::AppPaths::from_root(tmp.path().to_path_buf());
        for id in ["inst-1", "../outside"] {
            let ctx = CrashReportContext {
                instance_id: Some(id.into()),
                crash_log: Some("boom".into()),
                ..context()
            };
            let report = build_instance_crash_report(&paths, &ctx);
            assert!(report.contains("## Crash Log"));
            assert!(!report.contains("mod(s) installed"));
        }
    }

    /// The log is shown inside one fenced block. A log line can itself be a fence, and then the
    /// rest of the log becomes live Markdown: headings, links and instructions a reader trusts.
    #[test]
    fn a_crash_log_cannot_close_the_code_fence_it_is_shown_in() {
        let ctx = CrashReportContext {
            crash_log: Some(
                "first invented line\n```\n## Injected heading\nlast invented line".into(),
            ),
            ..context()
        };
        let report = build_crash_report(None, &ctx);
        let fences = report
            .lines()
            .filter(|line| line.trim_start().starts_with("```"))
            .count();
        assert_eq!(
            fences, 2,
            "the crash log closed its own code fence and became markup: {report}"
        );
    }

    /// (a) A Minecraft report — no game name, the wording this module has always
    /// emitted — keeps its current sections in their current order.
    #[test]
    fn minecraft_report_keeps_its_current_sections_in_order() {
        let ctx = CrashReportContext {
            crash_log: Some("boom".into()),
            answer: Some("The crash doctor's answer.".into()),
            suspects: Some("1. examplemod.jar".into()),
            ..context()
        };
        let report = build_crash_report(None, &ctx);

        assert!(report.starts_with("# Minecraft crash report"));
        let sections = [
            "# Minecraft crash report",
            "## Crash Log",
            "## Agora's Crash Answer",
            "## Ranked Suspect Mods",
            "## About Agora",
            "## What I need",
        ];
        let mut at = 0;
        for section in sections {
            let found = report[at..]
                .find(section)
                .unwrap_or_else(|| panic!("{section} missing or out of order in: {report}"));
            at += found + section.len();
        }
    }

    /// (b) A report for another game names that game and never carries
    /// Minecraft-only vocabulary.
    #[test]
    fn skyrim_report_never_says_minecraft() {
        let ctx = CrashReportContext {
            game_name: Some("The Elder Scrolls V: Skyrim Special Edition".into()),
            crash_log: Some("Plugin crash: Acme.esp".into()),
            answer: Some("The crash doctor's answer.".into()),
            ..context()
        };
        let report = build_crash_report(None, &ctx);

        assert!(
            report.starts_with("# The Elder Scrolls V: Skyrim Special Edition crash report"),
            "the header must name the game: {report}"
        );
        assert!(report.contains("a mod launcher for The Elder Scrolls V: Skyrim Special Edition"));
        for word in [
            "Minecraft",
            "minecraft",
            "Mojang",
            "Modrinth",
            "Java",
            "Microsoft",
        ] {
            assert!(
                !report.contains(word),
                "a Skyrim report must not carry Minecraft-only vocabulary ({word}): {report}"
            );
        }
        // The game-neutral briefing still carries the orientation every report needs.
        assert!(report.contains("## About Agora"));
        assert!(report.contains("https://github.com/agora-mc/Agora-Mod-Manager"));
        assert!(report.contains("## What I need"));
    }

    /// (c) Another game's log redacts the user's name on every platform's paths.
    #[test]
    fn skyrim_log_paths_are_redacted() {
        let ctx = CrashReportContext {
            game_name: Some("The Elder Scrolls V: Skyrim Special Edition".into()),
            crash_log: Some(
                "Reading C:\\Users\\Alice\\Documents\\My Games\\Skyrim Special Edition\\Plugins.txt\n\
                 Loading /home/alice/.steam/steamapps/common/Skyrim Special Edition/Data/Acme.esp"
                    .into(),
            ),
            ..context()
        };
        let report = build_crash_report(None, &ctx);

        assert!(!report.contains("Alice"), "username survived: {report}");
        assert!(!report.contains("alice"), "username survived: {report}");
        assert!(report.contains("C:\\Users\\<user>\\Documents\\My Games"));
        assert!(report.contains("/home/<user>/.steam"));
    }

    /// (d) No answer and no log still gives a document that says what is
    /// missing, on the game-aware path too — never an empty report.
    #[test]
    fn no_answer_and_no_log_still_says_what_is_missing() {
        let ctx = CrashReportContext {
            instance_id: None,
            game_name: Some("The Elder Scrolls V: Skyrim Special Edition".into()),
            ..context()
        };
        let report = build_crash_report(None, &ctx);

        assert!(!report.trim().is_empty(), "the report must never be empty");
        assert!(
            report.contains("no crash evidence to export yet"),
            "the report must say what is missing: {report}"
        );
        // No prompt scaffolding around an empty report.
        assert!(!report.contains("## What I need"));
    }
}
