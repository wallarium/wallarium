//! Where Scene user properties are bound, and which changes a running scene
//! can take without being prepared again.
//!
//! Only one binding class is applied in place: `color`, `alpha` and `visible`
//! of an image object, which the renderer already updates per frame for live
//! SceneScript. Every other consumer (effect uniforms, combos, text, particles,
//! camera, bloom, scripts) needs a new preparation. The classification reads
//! only the scene document, never textures or shaders.

use std::{collections::BTreeMap, path::Path};

use serde_json::Value;

use crate::{
    ContentError, Limits, PropertyRejection, PropertyValue, ResolvedProject, assets::Assets,
};

/// Bound on recorded binding sites per scene (corpus maximum is a few hundred).
const MAX_SITES: usize = 16_384;
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectField {
    Color,
    Alpha,
    Visible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Site {
    Object { object: usize, field: ObjectField },
    Other,
}

/// How a change of one property reaches a running scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenePropertyRoute {
    /// Nothing in the scene document reads it: store only.
    NoConsumer,
    /// Only image-object color/alpha/visibility read it: update in place.
    InPlace,
    /// Anything else reads it: the scene must be prepared again.
    Reprepare,
}

/// New composite state of one drawn image after a property change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImagePropertyUpdate {
    pub image: usize,
    /// Object RGB and alpha, as the loader resolves them.
    pub color: [f32; 4],
    pub visible: bool,
}

/// Result of planning one change against the images a running scene drew.
#[derive(Debug, Clone, PartialEq)]
pub enum ScenePropertyPlan {
    NoConsumer,
    Images(Vec<ImagePropertyUpdate>),
    Reprepare,
}

/// User-property bindings of one scene document plus the effective values
/// the running scene was prepared with.
#[derive(Debug, Clone)]
pub struct ScenePropertyBindings {
    asset: String,
    objects: Vec<Value>,
    props: Value,
    has_scripts: bool,
    sites: BTreeMap<String, Vec<Site>>,
}

impl ScenePropertyBindings {
    /// Reads the scene document of a resolved Scene project.
    ///
    /// # Errors
    /// Unreadable or oversized scene document, non-Scene project.
    pub fn load(
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
    ) -> Result<Self, ContentError> {
        let project = resolved.project();
        if project.kind() != crate::ProjectKind::Scene {
            return Err(crate::invalid(
                project.file(),
                "property bindings need a Scene",
            ));
        }
        let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
        let data = assets.json(project.file())?;
        Ok(Self::from_document(
            project.file(),
            &data,
            project.properties().clone(),
        ))
    }

    fn from_document(asset: &str, data: &Value, props: Value) -> Self {
        let authored_objects: &[Value] = data
            .get("objects")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let mut sites: BTreeMap<String, Vec<Site>> = BTreeMap::new();
        let mut has_scripts = false;
        let mut count = 0usize;
        let mut path = Vec::new();
        scan(
            data,
            &mut path,
            authored_objects,
            &mut sites,
            &mut has_scripts,
            &mut count,
        );
        if count > MAX_SITES {
            // Too many to track individually: treat everything as needing preparation.
            has_scripts = true;
        }
        Self {
            asset: asset.to_owned(),
            objects: authored_objects.to_vec(),
            props,
            has_scripts,
            sites,
        }
    }

    /// Static route of a change, from the document and current effective values.
    #[must_use]
    pub fn route(&self, name: &str) -> ScenePropertyRoute {
        // Scripts receive every user property (`applyUserProperties`, script
        // properties); the live worker has no change event yet.
        if self.has_scripts {
            return ScenePropertyRoute::Reprepare;
        }
        let Some(sites) = self.sites.get(name) else {
            return ScenePropertyRoute::NoConsumer;
        };
        for site in sites {
            match *site {
                Site::Other => return ScenePropertyRoute::Reprepare,
                Site::Object { object, field } => {
                    // An object invisible at preparation produced no image.
                    if field == ObjectField::Visible && !self.object_visible(object) {
                        return ScenePropertyRoute::Reprepare;
                    }
                }
            }
        }
        ScenePropertyRoute::InPlace
    }

    /// Plans a validated change against `object_images` (the image each scene
    /// object produced at preparation). Does not change the stored values.
    ///
    /// # Errors
    /// The value cannot be resolved by the scene loader rules.
    pub fn plan(
        &self,
        name: &str,
        authored: &Value,
        object_images: &[Option<usize>],
    ) -> Result<ScenePropertyPlan, ContentError> {
        // Unlike `route`, the actual drawn images are known here: a drawn
        // object hidden in place can be shown again in place.
        if self.has_scripts {
            return Ok(ScenePropertyPlan::Reprepare);
        }
        let Some(sites) = self.sites.get(name) else {
            return Ok(ScenePropertyPlan::NoConsumer);
        };
        let mut props = self.props.clone();
        set_value(&mut props, name, authored.clone());
        let mut updates: Vec<ImagePropertyUpdate> = Vec::new();
        for site in sites {
            let Site::Object { object, field } = *site else {
                return Ok(ScenePropertyPlan::Reprepare);
            };
            let Some(image) = object_images.get(object).copied().flatten() else {
                if field == ObjectField::Visible {
                    return Ok(ScenePropertyPlan::Reprepare);
                }
                continue; // Not drawn: a color/alpha change has nothing to show.
            };
            if updates.iter().any(|update| update.image == image) {
                continue;
            }
            let value = &self.objects[object];
            let rgb = crate::scene::vector(value.get("color"), [1.0; 3], &props, &self.asset)?;
            let alpha = crate::scene::number(value.get("alpha"), 1.0, &props, &self.asset)?;
            let visible = crate::scene::boolean(value.get("visible"), true, &props, &self.asset)?;
            updates.push(ImagePropertyUpdate {
                image,
                color: [rgb[0], rgb[1], rgb[2], alpha],
                visible,
            });
        }
        Ok(ScenePropertyPlan::Images(updates))
    }

    /// Records an applied change so later plans start from it.
    pub fn commit(&mut self, name: &str, authored: Value) {
        set_value(&mut self.props, name, authored);
    }

    /// Validates a typed value against the schema these bindings were loaded with.
    ///
    /// # Errors
    /// Unknown name or any schema rejection.
    pub fn validate(&self, name: &str, value: &PropertyValue) -> Result<Value, PropertyRejection> {
        let authored = self
            .props
            .get(name)
            .ok_or_else(|| PropertyRejection::unknown(name))?;
        crate::PropertySchema::from_authored(name, authored).validate(value)
    }

    fn object_visible(&self, object: usize) -> bool {
        crate::scene::boolean(
            self.objects[object].get("visible"),
            true,
            &self.props,
            &self.asset,
        )
        .unwrap_or(false)
    }
}

fn set_value(props: &mut Value, name: &str, authored: Value) {
    if let Some(definition) = props.get_mut(name).and_then(Value::as_object_mut) {
        definition.insert("value".into(), authored);
    }
}

fn binding_name(value: &Value) -> Option<&str> {
    match value.get("user")? {
        Value::String(name) => Some(name),
        // Conditional binding {"name":..,"condition":..}: never in place.
        Value::Object(user) => user.get("name").and_then(Value::as_str),
        _ => None,
    }
}

fn scan<'a>(
    value: &'a Value,
    path: &mut Vec<&'a str>,
    objects: &[Value],
    sites: &mut BTreeMap<String, Vec<Site>>,
    has_scripts: &mut bool,
    count: &mut usize,
) {
    if path.len() > MAX_DEPTH {
        *has_scripts = true;
        return;
    }
    match value {
        Value::Object(map) => {
            if map.get("script").is_some_and(|s| !s.is_null()) {
                *has_scripts = true;
            }
            if let Some(name) = binding_name(value) {
                *count += 1;
                let site = object_site(path, objects, value);
                if *count <= MAX_SITES {
                    sites.entry(name.to_owned()).or_default().push(site);
                }
            }
            for (key, child) in map {
                path.push(key);
                scan(child, path, objects, sites, has_scripts, count);
                path.pop();
            }
        }
        Value::Array(items) => {
            for child in items {
                path.push("[]");
                scan(child, path, objects, sites, has_scripts, count);
                path.pop();
            }
        }
        _ => {}
    }
}

/// `objects[i].color|alpha|visible` of an image object with a plain binding.
fn object_site(path: &[&str], objects: &[Value], binding: &Value) -> Site {
    // Array indices are not in `path`; recover the object by identity.
    let ["objects", "[]", field] = path else {
        return Site::Other;
    };
    let field = match *field {
        "color" => ObjectField::Color,
        "alpha" => ObjectField::Alpha,
        "visible" => ObjectField::Visible,
        _ => return Site::Other,
    };
    if !binding.get("user").is_some_and(Value::is_string) {
        return Site::Other;
    }
    let Some(object) = objects.iter().position(|object| {
        object
            .get(path[2])
            .is_some_and(|candidate| std::ptr::eq(candidate, binding))
    }) else {
        return Site::Other;
    };
    if objects[object]
        .get("image")
        .and_then(Value::as_str)
        .is_none()
    {
        return Site::Other; // Text, particles and sounds are prepared differently.
    }
    if field == ObjectField::Visible && in_hierarchy(objects, object) {
        // Visibility of a parent hides its descendants, and a child stays
        // hidden under a hidden parent: prepared again (decision `scene/live-visible-reprepare`).
        return Site::Other;
    }
    Site::Object { object, field }
}

fn in_hierarchy(objects: &[Value], object: usize) -> bool {
    let linked = |value: &Value| value.get("parent").is_some_and(|p| !p.is_null());
    if linked(&objects[object]) {
        return true;
    }
    let Some(id) = objects[object].get("id").filter(|id| !id.is_null()) else {
        return false;
    };
    objects.iter().any(|other| other.get("parent") == Some(id))
}

#[cfg(test)]
#[path = "scene_property_live_tests.rs"]
mod tests;
