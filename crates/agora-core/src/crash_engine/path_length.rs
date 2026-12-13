//! The answer's own finding for a deployment whose paths the game cannot open (S1).
//!
//! The crash log of a game that died reading a file it could not open names no mod: it names the
//! game's own loading code (`strcpy_s` while scanning `Data\Meshes`). The evidence that decides it
//! is Agora's launch check, so the launch keeps what it found in the instance folder
//! ([`crate::deployed_paths`]) and the crash analysis reads it back as an engine fact. The rule
//! lives here rather than in a game's pack: the limit is Windows', and the measurement is core's,
//! so no game's crash knowledge is needed and no published pack has to change.
//!
//! It is a lead, not a verdict: the finding says what was measured, and the level stops short of
//! "very likely" because a crash while loading meshes can have another cause.

use crate::crash_packs::built_in_identity;
use crate::deployed_paths::OverLongPaths;
use agora_game_api::crash::{
    AttrValue, Cause, Fact, Finding, Level, LocalText, Scalar, Scope, SourceAttribution,
};

/// The engine fact that carries what the launch check measured.
pub const FACT_KIND: &str = "core.deployed_paths";

/// The fact a crash analysis is given for a deployment whose paths are too long. Attributes are the
/// count and the longest path, so a rule could read them too.
pub fn fact(evidence: &OverLongPaths) -> Fact {
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert(
        "files_over".to_string(),
        AttrValue::Scalar(Scalar::Number(evidence.files_over as f64)),
    );
    attrs.insert(
        "longest".to_string(),
        AttrValue::Scalar(Scalar::Text(evidence.longest.clone())),
    );
    attrs.insert(
        "longest_length".to_string(),
        AttrValue::Scalar(Scalar::Number(evidence.longest_length as f64)),
    );
    attrs.insert(
        "folder_kept_its_old_name".to_string(),
        AttrValue::Scalar(Scalar::Bool(evidence.folder_kept_its_old_name)),
    );
    Fact {
        kind: FACT_KIND.to_string(),
        attrs,
        refs: Vec::new(),
        span: None,
    }
}

/// The finding for a run whose launch check found over-long paths, from the facts the analysis was
/// given. `None` when no such fact is present.
pub fn finding(engine_facts: &[Fact]) -> Option<Finding> {
    let fact = engine_facts.iter().find(|fact| fact.kind == FACT_KIND)?;
    let files_over = match fact.attrs.get("files_over") {
        Some(AttrValue::Scalar(Scalar::Number(count))) => *count as usize,
        _ => return None,
    };
    let longest = match fact.attrs.get("longest") {
        Some(AttrValue::Scalar(Scalar::Text(path))) => path.clone(),
        _ => return None,
    };
    let longest_length = match fact.attrs.get("longest_length") {
        Some(AttrValue::Scalar(Scalar::Number(length))) => *length as usize,
        _ => crate::deployed_paths::MAX_FILE_PATH + 1,
    };
    if files_over == 0 {
        return None;
    }
    let evidence = OverLongPaths {
        files_over,
        longest,
        longest_length,
        folder_kept_its_old_name: matches!(
            fact.attrs.get("folder_kept_its_old_name"),
            Some(AttrValue::Scalar(Scalar::Bool(true)))
        ),
    };
    let mut headline = LocalText::new();
    headline.insert("en".to_string(), headline_text(&evidence));
    let mut why = LocalText::new();
    why.insert(
        "en".to_string(),
        "This game cannot open a file whose full path is longer than the limit, so it stops while \
         it loads content rather than because of one mod. The files themselves are fine: where \
         Agora keeps them is what makes the path long."
            .to_string(),
    );
    Some(Finding {
        scope: Scope::Environment,
        level: Level::Likely,
        candidate: None,
        headline,
        why_not_sure: Some(why),
        source: agora_source(),
        evidence: Vec::new(),
        cause: Cause::GameInstall,
    })
}

fn headline_text(evidence: &OverLongPaths) -> String {
    let subject = if evidence.files_over == 1 {
        "1 of the game's deployed files has a path".to_string()
    } else {
        format!(
            "{} of the game's deployed files have paths",
            evidence.files_over
        )
    };
    format!(
        "This game cannot open a file whose full path is longer than {} characters, and {subject} \
         past that: the longest is '{}' at {} characters. {}",
        crate::deployed_paths::MAX_FILE_PATH,
        evidence.longest,
        evidence.longest_length,
        evidence.advice()
    )
}

fn agora_source() -> SourceAttribution {
    let identity = built_in_identity();
    SourceAttribution {
        plugin_id: identity.id,
        plugin_name: identity.name,
        plugin_version: identity.version,
        rule_id: Some("core.deployed_path_too_long".to_string()),
        rule_version: Some(1),
        parser_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn over(count: usize, longest: &str, length: usize) -> OverLongPaths {
        OverLongPaths {
            files_over: count,
            longest: longest.to_string(),
            longest_length: length,
            folder_kept_its_old_name: false,
        }
    }

    #[test]
    fn a_long_path_fact_names_path_length_as_a_likely_cause() {
        let facts = vec![fact(&over(808, "C:/deep/meshes/one.nif", 291))];
        let finding = finding(&facts).expect("a finding");
        assert_eq!(finding.level, Level::Likely);
        assert_eq!(finding.cause, Cause::GameInstall);
        assert_eq!(finding.scope, Scope::Environment);
        assert!(finding.candidate.is_none());
        let headline = finding.headline.get("en").expect("English");
        assert!(headline.contains("808"));
        assert!(headline.contains("C:/deep/meshes/one.nif"));
        assert!(headline.contains("291"));
        assert_eq!(
            finding.source.rule_id.as_deref(),
            Some("core.deployed_path_too_long")
        );
    }

    #[test]
    fn a_clean_check_and_no_check_name_nothing() {
        assert!(finding(&[]).is_none());
        assert!(finding(&[fact(&over(0, "", 0))]).is_none());
    }

    #[test]
    fn a_folder_that_could_not_be_renamed_makes_the_headline_about_freeing_it() {
        let mut evidence = over(2, "C:/deep/meshes/one.nif", 262);
        evidence.folder_kept_its_old_name = true;
        let finding = finding(&[fact(&evidence)]).expect("a finding");
        let headline = finding.headline.get("en").expect("English");
        assert!(
            headline.contains("Close anything using the game's folder"),
            "{headline}"
        );
        assert!(!headline.contains("data folder"), "{headline}");
    }

    #[test]
    fn one_file_reads_as_one_file() {
        let finding = finding(&[fact(&over(1, "C:/a", 260))]).expect("a finding");
        let headline = finding.headline.get("en").expect("English");
        assert!(headline.contains("1 of the game's deployed files"));
    }
}
