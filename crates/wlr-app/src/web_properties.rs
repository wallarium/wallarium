//! App boundary for Common's original authored schema and effective Web values.

use anyhow::{Context, Result, ensure};

pub(crate) fn configure(
    config: wlr_web::CefConfig,
    project: &wlr_content::ResolvedProject,
) -> Result<wlr_web::CefConfig> {
    ensure!(
        project.project().kind() == wlr_content::ProjectKind::Web,
        "Web properties require a resolved Web project"
    );
    // The resolved snapshot retains original definitions. Re-parsing projected
    // Project metadata here would lose defaults and preset-schema identity.
    config
        .with_resolved_user_properties(project)
        .context("configuring authored Web user properties")
}

#[cfg(test)]
#[path = "../tests/web_properties/config.rs"]
mod tests;
