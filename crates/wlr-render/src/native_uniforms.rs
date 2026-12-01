//! Prepared native uniform dependencies, independent of changing input pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dependency {
    Immutable,
    Material,
    Time,
    Audio,
}
#[derive(Debug)]
pub(super) struct State {
    pub dependency: Dependency,
    dirty: bool,
    #[cfg(test)]
    pub queue_writes: Option<u64>,
}
impl State {
    // make_pass initializes through create_buffer_init; first use needs no
    // redundant queue upload for prepared immutable/material parameters.
    pub fn initialized(dependency: Dependency) -> Self {
        Self {
            dependency,
            dirty: false,
            #[cfg(test)]
            queue_writes: Some(0),
        }
    }
    pub fn material_changed(&mut self) {
        if self.dependency == Dependency::Material {
            self.dirty = true;
        }
    }
    pub fn needs_write(&self) -> bool {
        self.dirty || matches!(self.dependency, Dependency::Time | Dependency::Audio)
    }
    // Call ONLY immediately after the real Queue::write_buffer boundary.
    pub fn written(&mut self) {
        #[cfg(test)]
        {
            self.queue_writes = self.queue_writes.and_then(|n| n.checked_add(1));
        }
        self.dirty = false;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn initialized_material_is_clean_and_only_actual_changes_dirty_it() {
        let mut material = State::initialized(Dependency::Material);
        assert!(!material.needs_write());
        material.material_changed();
        assert!(material.needs_write());
        material.written();
        assert!(!material.needs_write());
        assert_eq!(material.queue_writes, Some(1));
        material.queue_writes = Some(u64::MAX);
        material.material_changed();
        material.written();
        assert_eq!(material.queue_writes, None);
        assert!(!material.needs_write());
    }
    #[test]
    fn all_native_dependency_kinds_preserve_dynamic_updates() {
        for (kind, writes) in [
            (Dependency::Immutable, false),
            (Dependency::Material, false),
            (Dependency::Time, true),
            (Dependency::Audio, true),
        ] {
            let mut state = State::initialized(kind);
            assert_eq!(state.needs_write(), writes);
            state.material_changed();
            assert_eq!(state.needs_write(), writes || kind == Dependency::Material);
        }
    }
}
