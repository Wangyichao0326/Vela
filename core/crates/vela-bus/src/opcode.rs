//! Static (`TypeId`) and dynamic (runtime string) `Opcode` allocation and lookup.

use std::any::{TypeId, type_name};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use vela_protocol::{BusError, Command, Event, Opcode, OpcodeKind};

/// Validated identifier for a mounted module or dynamic plugin on the `Bus`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleId(Arc<str>);

impl ModuleId {
    /// Creates a new validated [`ModuleId`].
    ///
    /// # Errors
    ///
    /// Returns [`BusError::OpcodeConflict`] with an empty description if `id` is empty.
    pub fn new(id: impl AsRef<str>) -> Result<Self, BusError> {
        let raw = id.as_ref();
        if raw.trim().is_empty() {
            return Err(BusError::OpcodeConflict {
                opcode_name: "<empty_module_id>".to_owned(),
            });
        }
        Ok(Self(Arc::from(raw)))
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ModuleId({:?})", self.0)
    }
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Default)]
struct RegistryInner {
    static_map: HashMap<(TypeId, OpcodeKind), Opcode>,
    dynamic_by_name: HashMap<String, Opcode>,
    dynamic_owners: HashMap<Opcode, ModuleId>,
    id_to_name: HashMap<u64, String>,
}

/// Thread-safe registry mapping static Rust types and dynamic plugin names to [`Opcode`]s.
///
/// Numeric `Opcode` identifiers are strictly monotonic and never reused after unregistration.
#[derive(Default)]
pub struct OpcodeRegistry {
    next_id: AtomicU64,
    active_dynamic_count: AtomicUsize,
    inner: RwLock<RegistryInner>,
}

impl fmt::Debug for OpcodeRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpcodeRegistry")
            .field("active_dynamic_count", &self.active_dynamic_count())
            .finish_non_exhaustive()
    }
}

impl OpcodeRegistry {
    /// Creates an empty [`OpcodeRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active_dynamic_count: AtomicUsize::new(0),
            inner: RwLock::new(RegistryInner::default()),
        }
    }

    /// Returns the paired command [`Opcode`] for `C`, allocating one on first access.
    #[must_use]
    pub fn command_opcode<C: Command>(&self) -> Opcode {
        self.register_or_get_static::<C>(OpcodeKind::Command)
    }

    /// Returns the paired reply [`Opcode`] for `C`, allocating one on first access.
    #[must_use]
    pub fn reply_opcode<C: Command>(&self) -> Opcode {
        self.register_or_get_static::<C>(OpcodeKind::Reply)
    }

    /// Returns the broadcast [`Opcode`] for event `E`, allocating one on first access.
    #[must_use]
    pub fn event_opcode<E: Event>(&self) -> Opcode {
        self.register_or_get_static::<E>(OpcodeKind::Event)
    }

    /// Returns the control-plane [`Opcode`] for message type `M`, allocating one on first access.
    #[must_use]
    pub fn control_opcode<M: 'static>(&self) -> Opcode {
        self.register_or_get_static::<M>(OpcodeKind::Control)
    }

    /// Allocates or retrieves the static [`Opcode`] for `(TypeId::of::<T>(), kind)`.
    #[must_use]
    pub fn register_or_get_static<T: 'static>(&self, kind: OpcodeKind) -> Opcode {
        let key = (TypeId::of::<T>(), kind);
        if let Ok(guard) = self.inner.read()
            && let Some(opcode) = guard.static_map.get(&key).copied()
        {
            return opcode;
        }

        let Ok(mut guard) = self.inner.write() else {
            return Opcode::new(0, kind);
        };
        if let Some(opcode) = guard.static_map.get(&key).copied() {
            return opcode;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let opcode = Opcode::new(id, kind);
        let label = format!("{}::{}", kind, type_name::<T>());
        guard.static_map.insert(key, opcode);
        guard.id_to_name.insert(id, label);
        opcode
    }

    /// Allocates a new monotonic dynamic [`Opcode`] bound to `owner` and `name`.
    ///
    /// Numeric IDs are never reused even after [`Self::unregister_dynamic`] removes `name`.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::OpcodeConflict`] if `name` is empty or already actively registered.
    pub fn register_dynamic(
        &self,
        owner: &ModuleId,
        name: impl Into<String>,
        kind: OpcodeKind,
    ) -> Result<Opcode, BusError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(BusError::OpcodeConflict {
                opcode_name: "<empty_opcode_name>".to_owned(),
            });
        }

        let mut guard = self.inner.write().map_err(|_| BusError::OpcodeConflict {
            opcode_name: name.clone(),
        })?;

        if guard.dynamic_by_name.contains_key(&name) {
            return Err(BusError::OpcodeConflict { opcode_name: name });
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let opcode = Opcode::new(id, kind);
        guard.dynamic_by_name.insert(name.clone(), opcode);
        guard.dynamic_owners.insert(opcode, owner.clone());
        guard.id_to_name.insert(id, name);
        self.active_dynamic_count.fetch_add(1, Ordering::Relaxed);
        Ok(opcode)
    }

    /// Looks up an active dynamic [`Opcode`] by name.
    #[must_use]
    pub fn lookup_dynamic(&self, name: &str) -> Option<Opcode> {
        let guard = self.inner.read().ok()?;
        guard.dynamic_by_name.get(name).copied()
    }

    /// Returns the human-readable name for `opcode`, or a numeric fallback.
    #[must_use]
    pub fn name_of(&self, opcode: Opcode) -> String {
        if let Ok(guard) = self.inner.read()
            && let Some(name) = guard.id_to_name.get(&opcode.id())
        {
            return name.clone();
        }
        opcode.to_string()
    }

    /// Deactivates a dynamic [`Opcode`]; its numeric ID is permanently retired.
    pub fn unregister_dynamic(&self, opcode: Opcode) -> bool {
        let Ok(mut guard) = self.inner.write() else {
            return false;
        };
        if guard.dynamic_owners.remove(&opcode).is_none() {
            return false;
        }
        guard.dynamic_by_name.retain(|_, val| *val != opcode);
        self.active_dynamic_count.fetch_sub(1, Ordering::Relaxed);
        true
    }

    /// Deactivates all dynamic [`Opcode`]s owned by `owner` and returns them.
    pub fn unregister_dynamic_by_owner(&self, owner: &ModuleId) -> Vec<Opcode> {
        let Ok(mut guard) = self.inner.write() else {
            return Vec::new();
        };
        let retired: Vec<Opcode> = guard
            .dynamic_owners
            .iter()
            .filter_map(|(op, op_owner)| (op_owner == owner).then_some(*op))
            .collect();
        if retired.is_empty() {
            return retired;
        }
        for op in &retired {
            guard.dynamic_owners.remove(op);
        }
        guard.dynamic_by_name.retain(|_, op| !retired.contains(op));
        self.active_dynamic_count
            .fetch_sub(retired.len(), Ordering::Relaxed);
        retired
    }

    /// Returns the number of currently active dynamic opcodes.
    #[must_use]
    pub fn active_dynamic_count(&self) -> usize {
        self.active_dynamic_count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    struct CmdA;
    impl Command for CmdA {
        type Reply = ();
    }

    struct CmdB;
    impl Command for CmdB {
        type Reply = ();
    }

    #[test]
    fn static_reply_opcodes_do_not_collide_for_identical_reply_types() {
        let reg = OpcodeRegistry::new();
        let cmd_a = reg.command_opcode::<CmdA>();
        let rep_a = reg.reply_opcode::<CmdA>();
        let cmd_b = reg.command_opcode::<CmdB>();
        let rep_b = reg.reply_opcode::<CmdB>();

        assert_ne!(cmd_a, rep_a);
        assert_ne!(cmd_a, cmd_b);
        assert_ne!(rep_a, rep_b);
        assert_eq!(reg.command_opcode::<CmdA>(), cmd_a);
    }

    #[test]
    fn dynamic_opcodes_never_reuse_retired_ids() -> Result<(), Box<dyn Error>> {
        let reg = OpcodeRegistry::new();
        let owner = ModuleId::new("plugin.browser")?;

        let first = reg.register_dynamic(&owner, "plugin.browser.click", OpcodeKind::Command)?;
        assert_eq!(reg.active_dynamic_count(), 1);
        assert!(
            reg.register_dynamic(&owner, "plugin.browser.click", OpcodeKind::Command)
                .is_err()
        );

        assert!(reg.unregister_dynamic(first));
        assert_eq!(reg.active_dynamic_count(), 0);
        assert!(reg.lookup_dynamic("plugin.browser.click").is_none());

        let second = reg.register_dynamic(&owner, "plugin.browser.click", OpcodeKind::Command)?;
        assert!(second.id() > first.id());
        assert_ne!(first, second);
        Ok(())
    }
}
