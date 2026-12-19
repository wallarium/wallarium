//! What holds one worker launch and which project kind it may dispatch
//! (decision `manager/launch-containment-one-value`).
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use wlr_content::ProjectKind;

/// The key of the worker bootstrap that carries the [`Containment`].
pub(crate) const KEY: &str = "containment";

/// A kind the service epoch admits inside the service scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeKind {
    Scene,
    Video,
}

impl NativeKind {
    pub(crate) fn of(kind: ProjectKind) -> Option<Self> {
        match kind {
            ProjectKind::Scene => Some(Self::Scene),
            ProjectKind::Video => Some(Self::Video),
            _ => None,
        }
    }
    fn kind(self) -> ProjectKind {
        match self {
            Self::Scene => ProjectKind::Scene,
            Self::Video => ProjectKind::Video,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Scene => "scene",
            Self::Video => "video",
        }
    }
    fn parse(value: &Value) -> Result<Option<Self>> {
        match value {
            Value::Null => Ok(None),
            Value::String(name) if name == "scene" => Ok(Some(Self::Scene)),
            Value::String(name) if name == "video" => Ok(Some(Self::Video)),
            other => bail!("unknown admitted launch kind {other}"),
        }
    }
}

/// Where the browser groups of a Web launch under the delegated service live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WebContainment {
    /// Under the service root.
    Service,
    /// Under the generation's browser scope of this name.
    Beneath(String),
}

/// What holds one worker launch; the manager decides it once in
/// `launch_worker`, the worker binds its dispatch to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Containment {
    /// Neither a generation scope nor an epoch admission: any kind the
    /// worker resolves; Web goes through its own systemd scope.
    Open,
    /// Scene or Video held by the generation's root scope, admitted by the
    /// service epoch, or both; built only by [`Containment::native`].
    Native {
        root_scoped: bool,
        admitted: Option<NativeKind>,
    },
    /// Web under the delegated service.
    Web(WebContainment),
}

impl Containment {
    /// Refuses a Native launch that nothing holds.
    pub(crate) fn native(root_scoped: bool, admitted: Option<NativeKind>) -> Result<Self> {
        ensure!(
            root_scoped || admitted.is_some(),
            "a Scene/Video launch without a root scope requires the epoch admission"
        );
        Ok(Self::Native {
            root_scoped,
            admitted,
        })
    }

    /// Whether the generation's own scope holds this launch: the worker
    /// root of a Scene/Video generation or the browser of a Web one. A
    /// Shared group requires it (decision `shared/web-groups`).
    pub(crate) fn held_by_generation(&self) -> bool {
        matches!(
            self,
            Self::Native {
                root_scoped: true,
                ..
            } | Self::Web(WebContainment::Beneath(_))
        )
    }

    pub(crate) fn web(&self) -> Option<&WebContainment> {
        match self {
            Self::Web(web) => Some(web),
            Self::Open | Self::Native { .. } => None,
        }
    }

    /// The worker's check of the kind it actually dispatches.
    pub(crate) fn permits(&self, kind: ProjectKind) -> Result<()> {
        match self {
            Self::Open => {}
            Self::Web(_) => ensure!(
                kind == ProjectKind::Web,
                "contained Web permission requires actual Web dispatch"
            ),
            Self::Native {
                root_scoped,
                admitted,
            } => {
                ensure!(
                    admitted.is_none_or(|admitted| admitted.kind() == kind),
                    "service epoch permits only the admitted launch kind"
                );
                ensure!(
                    !root_scoped || NativeKind::of(kind).is_some(),
                    "owned scope permits only actual Scene/Video launch paths; Web/external scopes require separate ownership"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn value(&self) -> Value {
        match self {
            Self::Open => json!("open"),
            Self::Native {
                root_scoped,
                admitted,
            } => json!({"native":{"root_scoped":root_scoped,
                "admitted":admitted.map(NativeKind::name)}}),
            Self::Web(WebContainment::Service) => json!({"web":"service"}),
            Self::Web(WebContainment::Beneath(scope)) => json!({"web":{"beneath":scope}}),
        }
    }

    /// Reads the bootstrap's containment; an absent, unknown or incomplete
    /// form refuses the launch.
    pub(crate) fn parse(bootstrap: &Value) -> Result<Self> {
        let value = bootstrap
            .get(KEY)
            .context("worker bootstrap without its containment")?;
        if value == "open" {
            return Ok(Self::Open);
        }
        let (form, body) = single_entry(value)?;
        match form {
            "native" => {
                let (root_scoped, admitted) = match body.as_object() {
                    Some(fields) if fields.len() == 2 => (
                        fields.get("root_scoped").and_then(Value::as_bool),
                        fields.get("admitted").map(NativeKind::parse),
                    ),
                    _ => (None, None),
                };
                let (Some(root_scoped), Some(admitted)) = (root_scoped, admitted) else {
                    bail!("incomplete native containment {body}");
                };
                Self::native(root_scoped, admitted?)
            }
            "web" if body == "service" => Ok(Self::Web(WebContainment::Service)),
            "web" => {
                let (key, scope) = single_entry(body)?;
                match (key, scope.as_str()) {
                    ("beneath", Some(scope)) if !scope.is_empty() => {
                        Ok(Self::Web(WebContainment::Beneath(scope.to_owned())))
                    }
                    _ => bail!("unknown Web containment {body}"),
                }
            }
            _ => bail!("unknown containment {value}"),
        }
    }
}

fn single_entry(value: &Value) -> Result<(&str, &Value)> {
    match value.as_object() {
        Some(fields) if fields.len() == 1 => fields
            .iter()
            .next()
            .map(|(key, value)| (key.as_str(), value))
            .context("containment entry missing"),
        _ => bail!("unknown containment {value}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every() -> Vec<Containment> {
        let mut every = vec![
            Containment::Open,
            Containment::Web(WebContainment::Service),
            Containment::Web(WebContainment::Beneath("web-1-00aa".into())),
        ];
        for root_scoped in [false, true] {
            for admitted in [None, Some(NativeKind::Scene), Some(NativeKind::Video)] {
                if let Ok(native) = Containment::native(root_scoped, admitted) {
                    every.push(native);
                }
            }
        }
        every
    }

    #[test]
    fn every_containment_round_trips_through_its_bootstrap_key() {
        let every = every();
        assert_eq!(every.len(), 8, "Native without root scope needs admission");
        for containment in every {
            let bootstrap = json!({KEY: containment.value()});
            assert_eq!(Containment::parse(&bootstrap).unwrap(), containment);
        }
    }

    #[test]
    fn unknown_or_incomplete_containment_refuses_the_launch() {
        for value in [
            json!({}),
            json!({"containment":null}),
            json!({"containment":"native"}),
            json!({"containment":{"native":{"root_scoped":false,"admitted":null}}}),
            json!({"containment":{"native":{"root_scoped":true}}}),
            json!({"containment":{"native":{"root_scoped":true,"admitted":"web"}}}),
            json!({"containment":{"native":{"root_scoped":true,"admitted":null,"extra":1}}}),
            json!({"containment":{"web":"root"}}),
            json!({"containment":{"web":{"beneath":""}}}),
            json!({"containment":{"web":{"beneath":"a","extra":1}}}),
            json!({"containment":{"web":"service","open":true}}),
        ] {
            assert!(Containment::parse(&value).is_err(), "{value}");
        }
    }
}
