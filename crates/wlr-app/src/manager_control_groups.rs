//! The content check of the Shared processes a topology plan starts
//! (decision `shared/auto-topology`). Group commands are gone (decision
//! `protocol/v2-without-groups`): the manager alone decides which outputs
//! share a process, so a plan never holds content a Shared process cannot
//! show, and nothing here refuses `shared-unsupported-content`.
use std::collections::BTreeSet;

use anyhow::Result;
use wlr_control::protocol::ErrorCode;

use super::Refusal;
use crate::manager::error_text;

/// Resolve failures are `preflight-failed`; a `fit`, `position` or playback
/// rate a member's project does not take is `invalid-request`, as for a
/// separate output. A plan whose recipes differ is a manager defect
/// (`internal`): the planner groups only equal recipes that pass the static
/// Shared predicate. A Shared process runs SceneScript for its source
/// (decision `shared/live-scenescript-in-shared`).
pub(in crate::manager_runtime) fn check_shared_content(
    shared: &crate::config::shared::SharedConfig,
    touched: &BTreeSet<String>,
) -> Result<()> {
    for assignment in shared
        .assignments()
        .iter()
        .filter(|assignment| touched.contains(&assignment.output))
    {
        let resolved =
            crate::project_selection::resolve_assignment(assignment).map_err(|error| {
                anyhow::Error::new(Refusal::new(
                    ErrorCode::PreflightFailed,
                    format!("output {}: {}", assignment.output, error_text(&error)),
                ))
            })?;
        // One member that cannot play the group's rate refuses the command.
        crate::playback_rate::check(assignment.rate(), resolved.project().kind()).map_err(
            |error| {
                anyhow::Error::new(Refusal::new(
                    ErrorCode::InvalidRequest,
                    format!("output {}: {error}", assignment.output),
                ))
            },
        )?;
    }
    // An unsupported placement refuses the command, as for an independent output.
    for assignment in shared.assignments().iter().filter(|assignment| {
        touched.contains(&assignment.output)
            && !(assignment.fit.is_cover() && assignment.position.is_center())
    }) {
        let kind = crate::project_selection::resolve_assignment(assignment)
            .map_err(|error| {
                anyhow::Error::new(Refusal::new(
                    ErrorCode::PreflightFailed,
                    format!("output {}: {}", assignment.output, error_text(&error)),
                ))
            })?
            .project()
            .kind();
        crate::placement::check(&assignment.fit, assignment.position, kind).map_err(|error| {
            anyhow::Error::new(Refusal::new(
                ErrorCode::InvalidRequest,
                format!("output {}: {error}", assignment.output),
            ))
        })?;
    }
    // Only the groups that start: a wallpaper of another output can be gone.
    for group in shared.specifications().iter().filter(|group| {
        group
            .members
            .iter()
            .any(|member| touched.contains(&member.output))
    }) {
        shared
            .group_only(&group.id)
            .and_then(|group| group.plan().map(drop))
            .map_err(|error| {
                anyhow::Error::new(Refusal::new(
                    ErrorCode::Internal,
                    format!("topology plan holds a group its content does not allow: {error:#}"),
                ))
            })?;
    }
    Ok(())
}
