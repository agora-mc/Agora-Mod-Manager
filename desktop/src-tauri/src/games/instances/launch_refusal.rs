//! Launch refusals, as the findings the instance page shows. Every kind here is a blocking finding,
//! so the page offers "launch anyway" beside it; an error that is not one of these is a failure the
//! page reports as an error instead.

use super::{
    base_finding, diagnostic_finding, framework_finding, load_order_finding, CheckFinding,
};
use agora_core::game_launch::LaunchError;

pub(super) fn launch_refusal(error: &LaunchError) -> Option<Vec<CheckFinding>> {
    match error {
        LaunchError::RuntimeMismatch { findings } => {
            Some(findings.iter().map(framework_finding).collect())
        }
        LaunchError::LoadOrderProblems { findings } => {
            Some(findings.iter().map(load_order_finding).collect())
        }
        LaunchError::BaseDamaged { problems } => {
            Some(problems.iter().map(|p| base_finding(p, true)).collect())
        }
        // A game that cannot open a long path: the same blocking finding the check page shows.
        LaunchError::PathsTooLong { finding } => {
            Some(vec![diagnostic_finding(&finding.diagnostic())])
        }
        _ => None,
    }
}
