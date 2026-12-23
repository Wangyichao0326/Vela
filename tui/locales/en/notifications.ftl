model-choose = Use /model to add or select a model

model-profile-required = Configure a profile for this model in core.toml, then run /reload

model-switched = Model switched: { $provider } · { $model }

command-busy = A task is running. Press Esc or Ctrl+C to interrupt it first

policy-invalid = Choose interactive, workspace auto, or full auto

session-no-match = No session matches “{ $query }”

background-queue-start = Background session “{ $session }” started its queued turn

language-unknown = Unknown language “{ $language }”. Use en or zh

language-selected = UI language: English (en)

language-config = Using the language from tui.toml

mouse-invalid = Invalid value “{ $value }”. Use on or off

mouse-enabled = Terminal mouse capture enabled

mouse-disabled = Terminal mouse capture disabled. Select text to copy

command-unknown = Unknown command /{ $name }. Use /help for available commands

load-sessions-failed = Could not load sessions: { $error }

load-presets-failed = Could not load provider presets. { $error }
load-models-failed = Could not load models and profiles: { $error }

core-reloaded = Reloaded core settings (rev { $revision })

core-reload-failed = Could not reload core settings: { $error }

session-delete-failed = Could not delete the session: { $error }
session-peer-active = Another terminal is running this session. Read only until it finishes. Use /new for a new session.
session-trash-busy = This session is running. Move it to trash after it finishes.
session-trashed = Moved to trash. You can restore it from Trash.
session-restored = Session restored
session-restored-to-root = Original folder unavailable. Restored to the root.
session-purged = Session permanently deleted
session-draft-discarded = Unsaved session removed
session-action-pending = A session action is in progress
session-trash-load-failed = Could not load the trash: { $error }
session-restore-failed = Could not restore the session: { $error }
session-purge-failed = Could not permanently delete the session: { $error }
session-trash-cleared = Sessions permanently deleted: { $count }
session-trash-clear-partial = Completed { $count }. Failed { $failed }. { $error }

command-start-failed = Could not start the command: { $error }

config-warning = Configuration warning: { $error }

tui-reloaded-with-warning = Reloaded tui.toml with a warning: { $error }

tui-reloaded = Reloaded tui.toml

tui-reload-failed = Could not reload tui.toml. The previous configuration is still active: { $error }

run-failed = Run failed

run-failed-detail = Run failed: { $error }

run-interrupted = Run interrupted

context-summary = Compacted context: { $summary }

request-failed = Request failed: { $error }

request-invalid = Invalid request: { $error }

request-shutdown = Vela is shutting down: { $error }

request-session-busy = The session is busy: { $error }

request-session-missing = Session not found: { $error }

request-profile-missing = Profile not found: { $error }

request-approval-missing = Approval no longer available: { $error }

request-approval-scope = Invalid approval scope: { $error }
selection-copy = Copy
selection-copied = Copied { $count } characters
selection-sent = Sent a copy request to the terminal
path-unavailable = The file or directory is missing or inaccessible.
path-restricted = Vela does not open this type of file or directory.
path-open-failed = Could not open this path. Check your default app.
selection-failed = Could not copy. Try Shift+drag or /mouse off.
paste-failed = Cannot read the local clipboard. Check its contents or paste text using the terminal.
paste-invalid-file = Could not read the selected files or image format. No attachments added.
paste-image-too-large = Images are limited to 5 MiB and 32 megapixels each, 10 MiB per message.
paste-image-model = Image input is disabled for this model. Switch models or configure input_modalities.
paste-prompt-only = Paste images and files into a regular message.
session-resume-empty = No recent session in this workspace to resume.
