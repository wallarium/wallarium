//! Explicit synchronized Scene recipes, deliberately separate from runtime admission.
//! A plan compares retained metadata/recipes, not immutable prepared asset bytes.
use super::*;
use crate::pointer_input::PointerUse;
use wlr_content::{ProjectKind, ResolvedProject};

/// Limits of one Shared process's member list (decision `shared/auto-topology`:
/// more than four identical outputs are split into parts of at most four).
pub(crate) struct GroupLimits;

impl GroupLimits {
    /// Fewest members of a group. A group is the manager's runtime key of a
    /// Shared process, never the user's: when outputs leave it, the others
    /// keep running in a group of one (transition 2 of decision
    /// `shared/auto-topology`). The plan puts at least two outputs into a
    /// new Shared process; one output alone stays in its process only.
    pub(crate) const MIN_MEMBERS: usize = 1;
    /// Most members of a group.
    pub(crate) const MAX_MEMBERS: usize = 4;
    /// Accepted member counts.
    pub(crate) const MEMBERS: std::ops::RangeInclusive<usize> =
        Self::MIN_MEMBERS..=Self::MAX_MEMBERS;
    /// Most groups: every output in a smallest group.
    pub(crate) const MAX_GROUPS: usize = wlr_control::protocol::MAX_OUTPUTS / Self::MIN_MEMBERS;
    /// Longest group id, in bytes.
    pub(crate) const MAX_ID_BYTES: usize = 64;

    /// Whether `id` is a valid internal group id: 1..=[`Self::MAX_ID_BYTES`]
    /// bytes of ASCII letters, digits, `.`, `_` and `-`, beginning with a
    /// letter or digit.
    pub(crate) fn valid_id(id: &str) -> bool {
        id.len() <= Self::MAX_ID_BYTES
            && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    }
}

/// Stable configuration identity; never a runtime generation or a member ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupId(String);
impl GroupId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Group {
    id: GroupId,
    members: Vec<usize>,
}

/// The manager’s internal topology plan with explicit group membership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedConfig {
    assignments: Config,
    groups: Vec<Group>,
}

/// Owned launch configuration; carries no prepared-source sharing permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupSpecification {
    pub(crate) id: String,
    pub(crate) members: Vec<Assignment>,
}

impl GroupSpecification {
    /// Whether the manager hosts this group's sound (the controller audio
    /// actor and its clock). Only Scene audio is hosted, as for an independent
    /// output; a Video group plays its own single stream in the group process,
    /// held until the manager permits audio (decision `video/shared-group-single-decoder`).
    /// `sound` is the group's wallpaper sound: one wallpaper per group.
    pub(crate) fn hosted_audio(&self, sound: &WallpaperAudio) -> Result<bool> {
        let first = self.members.first().context("group has no members")?;
        if !sound.audible() {
            return Ok(false);
        }
        let resolved = crate::project_selection::resolve(&first.project, &first.dependencies)?;
        Ok(resolved.project().kind() == ProjectKind::Scene)
    }
}

/// Candidate recipe compatibility only. Every group remains pending prepared
/// actual source/dependency closure AND a positive sharing profile. Scene kind,
/// passthrough and equal recipes cannot prove global script/input state safety.
/// Unknown pointer/geometry-local dependencies must refuse future admission.
#[derive(Debug)]
pub(crate) struct RecipePlan<'config> {
    pub(crate) groups: Vec<GroupRecipe<'config>>,
    pub(crate) independent: Vec<(&'config Assignment, ResolvedProject)>,
}
/// There is deliberately no Ready/runnable/admission variant in this pure slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SharingValidation {
    PendingPreparedSourceAndPositiveSharingProfile,
}

#[derive(Debug)]
pub(crate) struct GroupRecipe<'config> {
    pub(crate) validation: SharingValidation,
    pub(crate) id: &'config GroupId,
    pub(crate) members: Vec<&'config Assignment>,
    pub(crate) source: ResolvedProject,
}

impl Config {
    /// Parses the manager's current topology plan with explicit group membership.
    /// This performs validation without starting any runtime resources.
    pub(crate) fn parse_shared_v2(bytes: &[u8]) -> Result<SharedConfig> {
        ensure!(bytes.len() <= MAX_BYTES, "config exceeds 1 MiB");
        let value: Value = serde_json::from_slice(bytes).context("parsing shared config")?;
        require_config_version(&value)?;
        let fields = object(
            &value,
            &["version", "assignments", "groups", "wallpapers", "manager"],
        )?;
        super::power::ManagerPower::from_document(&value)?;
        Wallpapers::edits_from_document(&value)?;
        let values = fields
            .get("assignments")
            .and_then(Value::as_array)
            .context("config assignments must be an array")?;
        // Reuse the single existing assignment parser, including its strict
        // policy/worker/audio/dependency validation.
        let assignments = Config {
            assignments: parse_assignments(values)?,
        };
        let values = fields
            .get("groups")
            .and_then(Value::as_array)
            .context("config groups must be an array")?;
        ensure!(
            values.len() <= GroupLimits::MAX_GROUPS,
            "shared config exceeds {} groups",
            GroupLimits::MAX_GROUPS
        );
        let by_output: BTreeMap<_, _> = assignments
            .assignments
            .iter()
            .enumerate()
            .map(|(index, assignment)| (assignment.output.as_str(), index))
            .collect();
        let mut ids = BTreeSet::new();
        let mut claimed = BTreeSet::new();
        let mut groups = Vec::with_capacity(values.len());
        for value in values {
            let fields = object(value, &["id", "members"])?;
            let id = text(fields, "id", GroupLimits::MAX_ID_BYTES)?;
            ensure!(
                GroupLimits::valid_id(&id),
                "group id requires 1..{} ASCII token bytes beginning with a letter or digit",
                GroupLimits::MAX_ID_BYTES
            );
            ensure!(ids.insert(id.clone()), "duplicate shared group id");
            let names = fields
                .get("members")
                .and_then(Value::as_array)
                .context("group members must be an array")?;
            ensure!(
                GroupLimits::MEMBERS.contains(&names.len()),
                "synchronized group requires {}..{} members",
                GroupLimits::MIN_MEMBERS,
                GroupLimits::MAX_MEMBERS
            );
            let mut members = Vec::with_capacity(names.len());
            for name in names {
                let name = name
                    .as_str()
                    .context("group member must be an output name")?;
                let index = *by_output
                    .get(name)
                    .with_context(|| format!("group member {name:?} has no assignment"))?;
                ensure!(
                    claimed.insert(index),
                    "repeated member or assignment in multiple shared groups"
                );
                members.push(index);
            }
            groups.push(Group {
                id: GroupId(id),
                members,
            });
        }
        Ok(SharedConfig {
            assignments,
            groups,
        })
    }
}

impl SharedConfig {
    pub(crate) fn assignments(&self) -> &[Assignment] {
        &self.assignments.assignments
    }
    pub(crate) fn specifications(&self) -> Vec<GroupSpecification> {
        self.groups
            .iter()
            .map(|group| GroupSpecification {
                id: group.id.as_str().to_owned(),
                members: group
                    .members
                    .iter()
                    .map(|&index| self.assignments.assignments[index].clone())
                    .collect(),
            })
            .collect()
    }

    /// Only group `id` with its members' assignments: what the group's root
    /// process is launched with, next to other groups and independent outputs.
    pub(crate) fn group_only(&self, id: &str) -> Result<Self> {
        let group = self
            .groups
            .iter()
            .find(|group| group.id.as_str() == id)
            .with_context(|| format!("no Shared group {id:?}"))?;
        Ok(Self {
            assignments: Config {
                assignments: group
                    .members
                    .iter()
                    .map(|&index| self.assignments.assignments[index].clone())
                    .collect(),
            },
            groups: vec![Group {
                id: group.id.clone(),
                members: (0..group.members.len()).collect(),
            }],
        })
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let assignments = self
            .assignments
            .assignments
            .iter()
            .map(Assignment::value)
            .collect::<Result<Vec<_>>>()?;
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|group| {
                let members: Vec<_> = group
                    .members
                    .iter()
                    .map(|&index| self.assignments.assignments[index].output.as_str())
                    .collect();
                json!({"id":group.id.as_str(),"members":members})
            })
            .collect();
        let version = super::document_version();
        let mut bytes = serde_json::to_vec_pretty(
            &json!({"version":version,"assignments":assignments,"groups":groups}),
        )?;
        bytes.push(b'\n');
        Config::parse_shared_v2(&bytes)?;
        Ok(bytes)
    }

    /// Resolve each assignment once using the existing anchored resolver. Only
    /// metadata and existing bounded import interfaces are read. No source entry
    /// is loaded/prepared and no execution resource is created.
    pub(crate) fn plan(&self) -> Result<RecipePlan<'_>> {
        let assignments = &self.assignments.assignments;
        let mut resolved = assignments
            .iter()
            .map(|assignment| crate::project_selection::resolve_assignment(assignment).map(Some))
            .collect::<Result<Vec<_>>>()?;
        let mut groups = Vec::with_capacity(self.groups.len());
        for group in &self.groups {
            let first = group.members[0];
            let source = resolved[first]
                .as_ref()
                .context("group source already consumed")?;
            grouped_imports(&assignments[first], source)?;
            for &index in &group.members[1..] {
                let other = resolved[index]
                    .as_ref()
                    .context("group member already consumed")?;
                compatible_recipe(&assignments[first], source, &assignments[index], other)
                    .with_context(|| {
                        format!(
                            "incompatible synchronized group {:?} member {:?}",
                            group.id.as_str(),
                            assignments[index].output
                        )
                    })?;
            }
            let source = resolved[first]
                .take()
                .context("group source already consumed")?;
            let members = group
                .members
                .iter()
                .map(|&index| &assignments[index])
                .collect();
            for &index in &group.members[1..] {
                drop(resolved[index].take());
            }
            groups.push(GroupRecipe {
                validation: SharingValidation::PendingPreparedSourceAndPositiveSharingProfile,
                id: &group.id,
                members,
                source,
            });
        }
        let independent = resolved
            .into_iter()
            .enumerate()
            .filter_map(|(index, source)| source.map(|source| (&assignments[index], source)))
            .collect();
        Ok(RecipePlan {
            groups,
            independent,
        })
    }
}

/// Why a resolved project cannot be shown by a Shared group, found without
/// preparing it. `code` is a stable kebab-case token from the one
/// vocabulary of separate reasons (`SeparateReason`: `unsupported-kind`,
/// `pointer`; review K0-3), reported as `inspect` →
/// `capabilities.shared.code`; `reason` is for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedRefusal {
    pub(crate) code: &'static str,
    pub(crate) reason: String,
}

impl std::fmt::Display for SharedRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for SharedRefusal {}

/// The project kinds that can run in a Shared process.
/// A Shared process runs one live SceneScript worker for its source (decision
/// `shared/live-scenescript-in-shared`). What is known only after the source
/// is prepared (output-local uniforms) is checked by `PreparedSource::new`:
/// the outputs then run separately and the refusal is cached (decision
/// `shared/refusal-cache`).
fn shared_compatibility(source: &ResolvedProject) -> Result<(), SharedRefusal> {
    match source.project().kind() {
        // Video: one decoder, media clock and sound for every output; each
        // output fills its own extent like an independent Video (decision `video/shared-group-single-decoder`).
        // Web: one browser with one view per distinct output viewport
        // (decision `shared/web-groups`).
        ProjectKind::Scene | ProjectKind::Video | ProjectKind::Web => Ok(()),
        _ => Err(SharedRefusal {
            code: "unsupported-kind",
            reason: "Shared groups show only Scene, Video and Web wallpapers".into(),
        }),
    }
}

/// Effective scenetexture paths address a winning preset namespace. Equal text
/// alone is insufficient: compare the exact anchored regular files exposed by
/// the existing resolver. Their identity is a recipe observation, NOT a digest
/// or an immutable-byte/admission proof. Missing/unknown closure fails closed.
fn grouped_imports(
    assignment: &Assignment,
    source: &ResolvedProject,
) -> Result<BTreeMap<String, (u64, u64)>> {
    let imports = shareable_imports(source)?;
    web_settings_fit(assignment, source)?;
    Ok(imports)
}

/// Browser settings belong to a Web wallpaper only.
fn web_settings_fit(
    assignment: &Assignment,
    source: &ResolvedProject,
) -> std::result::Result<(), SharedRefusal> {
    if assignment.web.is_some() && source.project().kind() != ProjectKind::Web {
        return Err(SharedRefusal {
            code: "unsupported-kind",
            reason: "Shared groups forbid Web backend settings on another wallpaper kind".into(),
        });
    }
    Ok(())
}

/// The import closure of content that can run in a Shared process.
fn shareable_imports(source: &ResolvedProject) -> Result<BTreeMap<String, (u64, u64)>> {
    shared_compatibility(source)?;
    import_closure(source)
}

/// The scenetexture import files of `source`'s effective values, by key:
/// their (device, inode) identity ([`grouped_imports`]).
fn import_closure(source: &ResolvedProject) -> Result<BTreeMap<String, (u64, u64)>> {
    let mut imports = BTreeMap::new();
    // PropertySnapshot already bounds definitions, depth, nodes and total bytes.
    for (key, definition) in source.properties().definitions() {
        if definition.authored().get("type").and_then(Value::as_str) != Some("scenetexture") {
            continue;
        }
        let relative = definition
            .value()
            .and_then(Value::as_str)
            .context("unknown scenetexture import value in shared recipe")?;
        if relative.is_empty() {
            continue;
        }
        let origin = source
            .value_import_origin(key)
            .context("unknown scenetexture winning import origin in shared recipe")?;
        let file = source
            .open_import(origin, relative)
            .with_context(|| format!("unavailable scenetexture closure for {key:?}"))?;
        let metadata = file.metadata()?;
        imports.insert(key.clone(), (metadata.dev(), metadata.ino()));
    }
    Ok(imports)
}

/// Checks whether the wallpaper can share a process at the current pointer setting.
pub(crate) fn shareable(
    assignment: &Assignment,
    source: &ResolvedProject,
    global_pointer: bool,
) -> std::result::Result<(), SharedRefusal> {
    shareable_with(assignment, source, global_pointer, || {
        crate::pointer_input::content_pointer_use(source, assignment.assets.as_deref())
    })
}

/// [`shareable`] with the pointer analysis given by the caller.
pub(crate) fn shareable_with(
    assignment: &Assignment,
    source: &ResolvedProject,
    global_pointer: bool,
    pointer_use: impl FnOnce() -> Result<PointerUse>,
) -> std::result::Result<(), SharedRefusal> {
    web_settings_fit(assignment, source)?;
    let enabled = crate::pointer_input::pointer_enabled(global_pointer, assignment.pointer);
    content_shareable(source, enabled, pointer_use)
}

/// Whether the content of `source` can run in a Shared process while pointer input is on or off
/// (`pointer_enabled`), as far as that is known before the source is prepared. The topology plan
/// ([`shareable_with`]) and `inspect` (`capabilities.shared`, with the input on) both ask here.
pub(crate) fn content_shareable(
    source: &ResolvedProject,
    pointer_enabled: bool,
    pointer_use: impl FnOnce() -> Result<PointerUse>,
) -> std::result::Result<(), SharedRefusal> {
    shareable_imports(source).map_err(|error| {
        error
            .downcast_ref::<SharedRefusal>()
            .cloned()
            .unwrap_or_else(|| SharedRefusal {
                code: "unsupported-kind",
                reason: format!("{error:#}"),
            })
    })?;
    match pointer_use() {
        Ok(pointer_use) => pointer_refusal(pointer_use, pointer_enabled).map_or(Ok(()), Err),
        Err(error) => Err(SharedRefusal {
            code: "unsupported-kind",
            reason: format!("the scene cannot be read: {error}"),
        }),
    }
}

/// The refusal of a wallpaper whose pointer use keeps it out of a group while
/// pointer input is `enabled`: only an exclusive consumer (decision
/// `shared/web-groups`, "Pointer").
pub(crate) fn pointer_refusal(pointer_use: PointerUse, enabled: bool) -> Option<SharedRefusal> {
    (enabled && pointer_use.exclusive()).then(|| SharedRefusal {
        code: "pointer",
        reason: "the wallpaper reads the pointer (parallax or a script reading the cursor)".into(),
    })
}

/// Whether two shareable assignments have the same effective recipe: one
/// Shared process can show both ([`compatible_recipe`]).
pub(crate) fn same_recipe(
    first: &Assignment,
    source: &ResolvedProject,
    other: &Assignment,
    candidate: &ResolvedProject,
) -> bool {
    grouped_imports(first, source)
        .and_then(|_| compatible_recipe(first, source, other, candidate))
        .is_ok()
}

/// The recipe of `assignment` resolved as `source`: what one Shared process
/// must share, field by field, each with the diagnostic of a difference.
/// The single source of [`compatible_recipe`] and [`recipe_identity`]: a
/// field added here is compared by both (review K6-2a).
///
/// Selected preset paths are deliberately excluded so equivalent aliases
/// remain compatible; output and fps are per output. Sound is not part of
/// the recipe: it belongs to the wallpaper, which the resolved base project
/// already names, so equal wallpapers share one process at any volume
/// (decision `audio/sound-belongs-to-wallpaper`). Existing Assignment has
/// no selectable Scene backend/quality/clock/seed; V2's strict parser rejects
/// invented policy keys. One browser has one sandbox profile and one pointer
/// policy for all its outputs, so the effective Web settings and, for content
/// whose pointer goes to each output's own view, the pointer switch are part
/// of the recipe (decision `shared/web-groups`).
fn recipe_fields(assignment: &Assignment, source: &ResolvedProject) -> [(&'static str, String); 9] {
    let imports = import_closure(source).map_err(|error| format!("{error:#}"));
    [
        (
            "resolved base project differs",
            format!("{:?}", source.base_root()),
        ),
        (
            "effective project/properties differ",
            format!("{:?}\n{:?}", source.project(), source.properties()),
        ),
        (
            "winning preset import closure differs",
            format!("{imports:?}"),
        ),
        // Conservative explicit allowlist/assets recipe equality.
        (
            "dependency/assets recipe differs",
            format!("{:?}\n{:?}", assignment.dependencies, assignment.assets),
        ),
        (
            "presentation policy differs",
            format!("{:?}", assignment.presentation_mode),
        ),
        // One process renders the group's canvas: one placement for all of it.
        (
            "fit/position differs",
            format!("{:?}\n{:?}", assignment.fit, assignment.position),
        ),
        // One process and one media clock show the whole group.
        (
            "playback rate differs",
            format!("{:?}", assignment.playback_rate),
        ),
        // Absent settings are the default settings; the whole structure is
        // compared, so a new browser option is part of the recipe.
        (
            "web settings differ",
            format!("{:?}", assignment.web.clone().unwrap_or_default()),
        ),
        (
            "pointer setting differs",
            if PointerUse::of_kind(source.project().kind()) == Some(PointerUse::PerOutput) {
                format!("{:?}", assignment.pointer)
            } else {
                String::new()
            },
        ),
    ]
}

/// [`recipe_fields`] as one text: two assignments [`compatible_recipe`]
/// accepts as one recipe give the same text, and only those. The key of the
/// post-prepare refusal cache (decision `shared/refusal-cache`).
pub(crate) fn recipe_identity(assignment: &Assignment, source: &ResolvedProject) -> String {
    recipe_fields(assignment, source)
        .iter()
        .map(|(field, value)| format!("{field}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `other` (resolved as `candidate`) may share one process with `first`
/// (resolved as `source`): `other` passes the Shared admission
/// ([`grouped_imports`]) and has the same [`recipe_fields`]; the error names
/// the first field that differs.
fn compatible_recipe(
    first: &Assignment,
    source: &ResolvedProject,
    other: &Assignment,
    candidate: &ResolvedProject,
) -> Result<()> {
    grouped_imports(other, candidate)?;
    let differs = recipe_fields(first, source)
        .into_iter()
        .zip(recipe_fields(other, candidate))
        .find(|(mine, theirs)| mine.1 != theirs.1);
    if let Some(((field, _), _)) = differs {
        bail!("{field}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/config/shared_groups.rs"]
mod tests;
