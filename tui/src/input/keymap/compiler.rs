//! Keymap compiler, validation rules, and structured diagnostics.

use std::collections::HashMap;

use crate::config::KeymapConfig;
use crate::input::normalize::NormalizedKey;

use super::chord::{ChordParseError, KeyChord, KeyCode, KeyModifiers};
use super::defaults::{
    ApprovalAction, CompletionAction, ComposerAction, GlobalAction, KeymapScope,
    OverlayCommonAction, OverlayPickerAction, OverlayViewerAction, QueuePausedAction,
    SidebarAction, TimelineAction,
};
use super::specs::{
    compile_approval, compile_completion, compile_composer, compile_global, compile_overlay_common,
    compile_overlay_picker, compile_overlay_viewer, compile_queue_paused, compile_sidebar,
    compile_timeline,
};

/// Non-fatal diagnostic produced while compiling `[input.keymap]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapDiagnostic {
    /// An unparsable chord string was skipped and fell back if needed.
    InvalidChord {
        /// Scope name.
        scope: KeymapScope,
        /// Action name.
        action: &'static str,
        /// Raw chord string from config.
        chord: String,
        /// Parse failure reason.
        error: ChordParseError,
    },
    /// `[input.keymap.global]` attempted to bind a bare printable character.
    UnsafeGlobalBinding {
        /// Action name.
        action: &'static str,
        /// Rejected chord.
        chord: KeyChord,
    },
    /// Two actions in the same scope bound the same chord; later binding won.
    ConflictOverwritten {
        /// Scope name.
        scope: KeymapScope,
        /// Conflicting chord.
        chord: KeyChord,
        /// Action whose binding was overwritten.
        previous_action: &'static str,
        /// Action that took over the chord.
        new_action: &'static str,
    },
}

/// Compiled lookup table for a single scope.
#[derive(Debug, Clone)]
pub(crate) struct CompiledScope<A> {
    bindings: HashMap<KeyChord, A>,
}

impl<A: Copy> CompiledScope<A> {
    pub(crate) fn lookup(&self, key: NormalizedKey) -> Option<A> {
        let exact = KeyChord::new(key.code, key.modifiers);
        if let Some(&action) = self.bindings.get(&exact) {
            return Some(action);
        }

        // Relax layout-induced implicit SHIFT on non-alphanumeric punctuation (e.g. `?`, `!`, `/`).
        if let KeyCode::Char(ch) = key.code
            && !ch.is_ascii_alphanumeric()
            && ch != ' '
            && key.modifiers == KeyModifiers::SHIFT
        {
            return self
                .bindings
                .get(&KeyChord::new(KeyCode::Char(ch), KeyModifiers::NONE))
                .copied();
        }
        None
    }
}

/// Compiled read-only keymap across all 8 scopes.
#[derive(Debug, Clone)]
pub(crate) struct CompiledKeymap {
    pub global: CompiledScope<GlobalAction>,
    pub composer: CompiledScope<ComposerAction>,
    pub completion: CompiledScope<CompletionAction>,
    pub approval: CompiledScope<ApprovalAction>,
    pub queue_paused: CompiledScope<QueuePausedAction>,
    pub overlay_common: CompiledScope<OverlayCommonAction>,
    pub overlay_picker: CompiledScope<OverlayPickerAction>,
    pub overlay_viewer: CompiledScope<OverlayViewerAction>,
    pub sidebar: CompiledScope<SidebarAction>,
    pub timeline: CompiledScope<TimelineAction>,
}

impl CompiledKeymap {
    /// Compiles `[input.keymap]` with defaults, safety guards, and conflict diagnostics.
    #[must_use]
    pub(crate) fn compile(config: &KeymapConfig) -> (Self, Vec<KeymapDiagnostic>) {
        let mut diagnostics = Vec::new();
        let compiled = Self {
            global: compile_global(config, &mut diagnostics),
            composer: compile_composer(config, &mut diagnostics),
            completion: compile_completion(config, &mut diagnostics),
            approval: compile_approval(config, &mut diagnostics),
            queue_paused: compile_queue_paused(config, &mut diagnostics),
            overlay_common: compile_overlay_common(config, &mut diagnostics),
            overlay_picker: compile_overlay_picker(config, &mut diagnostics),
            overlay_viewer: compile_overlay_viewer(config, &mut diagnostics),
            sidebar: compile_sidebar(config, &mut diagnostics),
            timeline: compile_timeline(config, &mut diagnostics),
        };
        (compiled, diagnostics)
    }
}

pub(crate) struct ActionSpec<'a, A> {
    pub name: &'static str,
    pub action: A,
    pub defaults: &'a [&'a str],
    pub overrides: Option<&'a [String]>,
    pub require_non_empty: bool,
}

pub(crate) fn compile_scope<A: Copy + Eq>(
    scope: KeymapScope,
    specs: &[ActionSpec<'_, A>],
    disallow_bare_char: bool,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<A> {
    let mut bindings: HashMap<KeyChord, (A, &'static str)> = HashMap::new();

    for spec in specs {
        let chords = resolve_action_chords(scope, spec, disallow_bare_char, diagnostics);
        for chord in chords {
            if let Some((prev_action, prev_name)) = bindings.insert(chord, (spec.action, spec.name))
                && prev_action != spec.action
            {
                diagnostics.push(KeymapDiagnostic::ConflictOverwritten {
                    scope,
                    chord,
                    previous_action: prev_name,
                    new_action: spec.name,
                });
            }
        }
    }

    CompiledScope {
        bindings: bindings
            .into_iter()
            .map(|(chord, (action, _))| (chord, action))
            .collect(),
    }
}

fn resolve_action_chords<A>(
    scope: KeymapScope,
    spec: &ActionSpec<'_, A>,
    disallow_bare_char: bool,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> Vec<KeyChord> {
    let Some(user_specs) = spec.overrides else {
        return parse_defaults(spec.defaults);
    };

    if user_specs.is_empty() {
        return if spec.require_non_empty {
            parse_defaults(spec.defaults)
        } else {
            Vec::new()
        };
    }

    let mut valid = Vec::with_capacity(user_specs.len());
    for raw in user_specs {
        match KeyChord::parse(raw) {
            Ok(chord) if disallow_bare_char && is_bare_printable_char(chord) => {
                diagnostics.push(KeymapDiagnostic::UnsafeGlobalBinding {
                    action: spec.name,
                    chord,
                });
            }
            Ok(chord) => valid.push(chord),
            Err(error) => {
                diagnostics.push(KeymapDiagnostic::InvalidChord {
                    scope,
                    action: spec.name,
                    chord: raw.clone(),
                    error,
                });
            }
        }
    }

    if valid.is_empty() {
        parse_defaults(spec.defaults)
    } else {
        valid
    }
}

fn parse_defaults(defaults: &[&str]) -> Vec<KeyChord> {
    defaults
        .iter()
        .filter_map(|raw| KeyChord::parse(raw).ok())
        .collect()
}

const fn is_bare_printable_char(chord: KeyChord) -> bool {
    matches!(chord.code, KeyCode::Char(_)) && !chord.modifiers.has_command_modifier()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GlobalKeymapConfig, InputConfig, SidebarKeymapConfig};

    #[test]
    fn default_config_compiles_without_diagnostics() {
        let (_compiled, diagnostics) = CompiledKeymap::compile(&KeymapConfig::default());
        assert!(diagnostics.is_empty(), "diagnostics={diagnostics:?}");
    }

    #[test]
    fn rejects_bare_printable_char_in_global_and_keeps_default() {
        let config = KeymapConfig {
            global: GlobalKeymapConfig {
                toggle_sidebar: Some(vec!["a".to_owned(), "/".to_owned(), "?".to_owned()]),
                ..GlobalKeymapConfig::default()
            },
            ..KeymapConfig::default()
        };

        let (compiled, diagnostics) = CompiledKeymap::compile(&config);
        assert_eq!(diagnostics.len(), 3);
        assert!(
            diagnostics
                .iter()
                .all(|d| matches!(d, KeymapDiagnostic::UnsafeGlobalBinding { .. }))
        );

        assert_eq!(
            compiled.global.lookup(NormalizedKey {
                code: KeyCode::Char('b'),
                modifiers: KeyModifiers::CTRL,
                is_repeat: false,
            }),
            Some(GlobalAction::ToggleSidebar)
        );
    }

    #[test]
    fn invalid_chord_falls_back_to_default_and_reports_diagnostic() {
        let config = KeymapConfig {
            global: GlobalKeymapConfig {
                open_command_palette: Some(vec!["ctlr+k".to_owned()]),
                ..GlobalKeymapConfig::default()
            },
            ..KeymapConfig::default()
        };

        let (compiled, diagnostics) = CompiledKeymap::compile(&config);
        assert!(matches!(
            diagnostics.as_slice(),
            [KeymapDiagnostic::InvalidChord {
                scope: KeymapScope::Global,
                action: "open_command_palette",
                ..
            }]
        ));
        assert_eq!(
            compiled.global.lookup(NormalizedKey {
                code: KeyCode::Char('k'),
                modifiers: KeyModifiers::CTRL,
                is_repeat: false,
            }),
            Some(GlobalAction::OpenCommandPalette)
        );
    }

    #[test]
    fn intra_scope_conflict_overwrites_earlier_binding_with_warning() {
        let config = KeymapConfig {
            sidebar: SidebarKeymapConfig {
                select_prev: Some(vec!["k".to_owned()]),
                select_next: Some(vec!["k".to_owned()]),
                ..SidebarKeymapConfig::default()
            },
            ..KeymapConfig::default()
        };

        let (compiled, diagnostics) = CompiledKeymap::compile(&config);
        assert!(matches!(
            diagnostics.as_slice(),
            [KeymapDiagnostic::ConflictOverwritten {
                scope: KeymapScope::Sidebar,
                previous_action: "select_prev",
                new_action: "select_next",
                ..
            }]
        ));
        assert_eq!(
            compiled.sidebar.lookup(NormalizedKey {
                code: KeyCode::Char('k'),
                modifiers: KeyModifiers::NONE,
                is_repeat: false,
            }),
            Some(SidebarAction::SelectNext)
        );
    }

    #[test]
    fn partial_toml_override_preserves_other_defaults() {
        let raw = r#"
mouse_enabled = false

[keymap.composer]
submit = ["ctrl+enter"]
"#;
        let parsed: Result<InputConfig, _> = toml::from_str(raw);
        let Ok(parsed) = parsed else {
            assert!(parsed.is_ok(), "toml should parse cleanly");
            return;
        };
        assert!(!parsed.mouse_enabled);
        let (compiled, diagnostics) = CompiledKeymap::compile(&parsed.keymap);
        assert_eq!(diagnostics.len(), 0);
        assert_eq!(
            compiled.composer.lookup(NormalizedKey {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::CTRL,
                is_repeat: false,
            }),
            Some(ComposerAction::Submit)
        );
        assert_eq!(
            compiled.composer.lookup(NormalizedKey {
                code: KeyCode::Char('j'),
                modifiers: KeyModifiers::CTRL,
                is_repeat: false,
            }),
            Some(ComposerAction::Newline)
        );
    }
}
