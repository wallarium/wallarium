//! The manager's desired state in edit form: assignments per output plus the
//! Shared processes (internal groups) over them.
//!
//! Groups are not part of the saved desired state or the protocol any more
//! (decision `shared/auto-topology`): they are the manager's topology plan
//! (`plan_topology`), kept here so the Shared runtime keys its processes by
//! them (`Subject::Group`, scope `@shared:<id>`). Nothing here touches the
//! store, workers or the file system.
use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};

use crate::config::{Assignment, Config, RuntimeConfig, shared::SharedConfig};

/// One saved group: stable id and member outputs in group order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupEntry {
    pub id: String,
    pub members: Vec<String>,
}

/// Desired state in edit form: one assignment per output plus groups over them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Desired {
    pub assignments: BTreeMap<String, Assignment>,
    pub groups: Vec<GroupEntry>,
}

impl Desired {
    /// The manager's current desired state: the independent map, or the
    /// Shared config (its assignments are the source of truth).
    pub(crate) fn from_parts(
        independent: &BTreeMap<String, Assignment>,
        shared: Option<&SharedConfig>,
    ) -> Self {
        let Some(shared) = shared else {
            return Self {
                assignments: independent.clone(),
                groups: Vec::new(),
            };
        };
        Self {
            assignments: shared
                .assignments()
                .iter()
                .map(|assignment| (assignment.output.clone(), assignment.clone()))
                .collect(),
            groups: shared
                .specifications()
                .into_iter()
                .map(|group| GroupEntry {
                    id: group.id,
                    members: group.members.into_iter().map(|m| m.output).collect(),
                })
                .collect(),
        }
    }

    /// Validated runtime form: independent without groups, Shared with them.
    pub(crate) fn to_runtime(&self) -> Result<RuntimeConfig> {
        let assignments: Vec<Assignment> = self.assignments.values().cloned().collect();
        if self.groups.is_empty() {
            let config = Config { assignments };
            // `encode` re-parses: the strict validator sees every result.
            config.encode()?;
            return Ok(RuntimeConfig::Independent(config));
        }
        let version = crate::config::document_version();
        let values = assignments
            .iter()
            .map(Assignment::value)
            .collect::<Result<Vec<Value>>>()?;
        let groups: Vec<Value> = self
            .groups
            .iter()
            .map(|group| json!({"id": group.id, "members": group.members}))
            .collect();
        let document = json!({"version": version, "assignments": values, "groups": groups});
        Ok(RuntimeConfig::Shared(Config::parse_shared_v2(
            &serde_json::to_vec(&document)?,
        )?))
    }

    pub(crate) fn group(&self, id: &str) -> Option<&GroupEntry> {
        self.groups.iter().find(|group| group.id == id)
    }

    /// Whether `next` gives `output` a new intent: another assignment. The
    /// same for every output, whatever process the topology puts it in
    /// (decision `protocol/v2-without-groups`, review H N21): a change of
    /// topology alone is no new intent.
    pub(crate) fn renews(&self, next: &Self, output: &str) -> bool {
        self.assignments.get(output) != next.assignments.get(output)
    }

    /// Group of `output`, if it is a member of one.
    pub(crate) fn group_of(&self, output: &str) -> Option<&GroupEntry> {
        self.groups
            .iter()
            .find(|group| group.members.iter().any(|member| member == output))
    }
}

#[cfg(test)]
#[path = "../tests/manager/group_edit.rs"]
mod tests;
