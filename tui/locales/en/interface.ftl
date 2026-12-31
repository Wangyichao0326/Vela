sessions-tab = Sessions
session-trash-tab = Trash
session-sidebar-new = New
session-sidebar-tips = Tips:
composer-clear = Clear input
session-sidebar-delete = Delete
session-sidebar-purge = Purge
session-sidebar-close = Close
session-age-seconds = { $count }s
session-age-minutes = { $count }m
session-age-hours = { $count }h
session-age-days = { $count }d
session-trash-loading = Loading trash…
session-trash-empty = Trash is empty
session-trash-unavailable = Click to retry
session-trash-just-now = just now
session-trash-minutes = { $count } min ago
session-trash-hours = { $count } h ago
session-trash-days = { $count } d ago
session-restore-action = Restore
session-purge-action = Delete permanently
session-purge-warning = The session and all history will be lost.
session-empty-trash-button = Empty…
session-empty-trash = Empty trash
session-empty-trash-count = Sessions to delete: { $count }
session-empty-trash-warning = The sessions and their history will be permanently deleted.
session-action-cancel = Cancel
session-action-help = ↑↓ Move · Enter Confirm · Esc Cancel
session-action-warning-short = No undo
session-draft-discard = Discard session
session-draft-warning = Unsaved session. Discarding is final.
session-select-after-trash = Select a session

sessions-empty = No sessions here

mode-interactive = interactive

mode-workspace-auto = workspace auto

mode-full-auto = full auto

policy-picker-title = Permission mode

effort-off = Off

effort-minimal = minimal

effort-low = low

effort-medium = medium

effort-high = high
effort-xhigh = xhigh

effort-max = max

model-required = Use /model to add a model
provider-required = Use /provider to add a provider

model-switch-tab = Switch model
model-providers-tab = Manage providers
model-search-models = Search models or providers
model-search-providers = Search providers
model-providers-configured = { $count } configured
model-providers-empty = No providers configured yet
model-providers-no-matches = No matching providers

model-config-add = Use /provider or edit providers.toml to add a provider and model.

model-config-reload = Run /reload, then use /model to select a model.

model-no-matches = No matching models
model-empty = No models configured yet.
model-picker-help = ↑↓ Move · Space Role · Enter/Esc Close
model-picker-effort-help = ↑↓ Move · Space Role · → Effort · Enter/Esc Close
model-picker-empty-help = → Set up models · Enter/Esc Close
model-picker-close-help = Enter/Esc Close
model-role-title = Model / Choose role
model-role-manager = 🧠 Set as Manager
model-role-worker = ✋ Set as Worker
model-role-clear-worker = ✋ Remove Worker
model-role-unset = Not selected
model-role-off = Disabled
model-role-effort-auto = auto
model-role-effort-auto-hint = Worker thinking effort is chosen dynamically by Manager
model-role-manager-required = Select at least one Manager (main model)
model-role-tool-calling-required = { $model } lacks tool calling and cannot be assigned as { $role }
model-hybrid-saved = Worker updated for the next turn
model-providers-help = ↑↓ Move · → Open · Del Remove · ← Back
model-providers-busy-help = ↑↓ Move · ← Back
picker-help = ↑↓ Move · → Confirm · ← Back
model-choice-help = ↑↓ Move · Enter/→ Confirm · Esc/← Back
model-form-help = Tab Next field · ←→ Cursor · Esc Back
model-multiselect-help = ↑↓ Move · Space Toggle · Ctrl+A All · → Confirm · ← Back
model-multiselect-selected-help = ↑↓ Move · Space Toggle · Ctrl+A All · → Save ({ $count }) · ← Back
model-pending-help = Please wait · ← Cancel test
model-manage-title = Model / Manage providers and models
model-provider-manage-title = Model / Provider
model-provider-one = 1 model
model-provider-count = { $count } models
model-provider-title = Model / Manage / Add provider
model-add-title = Model / Manage / Add models
model-probe-title = Model / Manage / Test connectivity
model-remove-title = Model / Manage / Remove provider
model-thinking-title = Model / Thinking effort
model-saved-title = Model / Saved
model-discard-title = Discard unsaved changes?
model-add-provider = + Add provider
model-add-models = Add models
model-test = Test connectivity
model-remove = Remove provider
model-no-test-models = Add a model to this provider first
model-custom-provider = Custom provider…
model-adapter-unavailable = Adapter unavailable
model-provider-name = Provider name
model-protocol-auto = Automatic ({ $protocol })
model-protocol = Protocol
model-base-url = Base URL
model-auth = Authentication
model-auth-none = None
model-auth-env = Environment variable
model-auth-inline = Enter API key
model-auth-oauth = Browser sign-in (OAuth)
model-presets-oauth-section = OAuth
model-presets-api-section = API
model-oauth-preset-openai = OpenAI · ChatGPT subscription
model-oauth-preset-openrouter = OpenRouter · Browser sign-in
model-oauth-preset-xai = xAI · Grok subscription (Device Flow)
model-oauth-preset-kimi-cn = Kimi Code · China subscription (Device Flow)
model-oauth-preset-kimi-global = Kimi Code · Global subscription (Device Flow)
model-oauth-preset-copilot = GitHub Copilot · Subscription (Device Flow)
model-oauth-account = Account slot
model-oauth-start = Sign in with browser
model-oauth-reauth = Sign in again
model-oauth-status-connected = ✓ Signed in ({ $account })
model-oauth-storage-openai = Credentials are stored in auth.toml (0600 permissions) and refreshed automatically.
model-oauth-storage-openrouter = Browser sign-in provisions an API key into this form before you save.
model-oauth-storage-device = Tokens are stored in auth.toml (0600 permissions) and refreshed automatically.
model-oauth-storage-copilot = GitHub and Copilot session tokens are stored in auth.toml (0600 permissions) and exchanged automatically.
model-oauth-unofficial-notice = Note: Uses a community/unofficial integration with a public CLI/extension client_id.
model-oauth-client-id-env = Override client_id via environment variable: { $env }
model-oauth-title = Browser sign-in
model-oauth-starting = Starting OAuth login…
model-oauth-waiting-browser = Opened browser. Complete sign-in there and you'll return automatically.
model-oauth-listening = Listening on { $uri }
model-oauth-waiting-tip = If the browser stops on an error page or doesn't redirect, copy the link or paste the callback URL manually.
model-oauth-waiting-manual = Open the sign-in link in your browser, then paste the full callback URL below.
model-oauth-device-opened = Opened browser. Confirm the code below to finish signing in.
model-oauth-device-manual = Open the verification URL in your browser and enter the code below.
model-oauth-device-code = User code: { $code }
model-oauth-device-url = URL: { $url }
model-oauth-device-waiting = Waiting for authorization (expires in ~{ $minutes } min)…
model-oauth-copy-code = Copy user code
model-oauth-code-copied = Copied user code to clipboard.
model-oauth-callback = Callback URL
model-oauth-callback-detected = Authorization code detected — press Enter to submit.
model-oauth-callback-error-detected = Authorization error detected in callback URL — press Enter to view.
model-oauth-open-browser = Open browser again
model-oauth-copy-url = Copy sign-in URL
model-oauth-manual-mode = Paste callback URL manually…
model-oauth-reopened = Sent sign-in link to your browser.
model-oauth-copied = Copied sign-in URL to clipboard.
model-oauth-submit-callback = Submit callback URL
model-oauth-cancel = Cancel sign-in
model-oauth-cancelled = Sign-in cancelled.
model-oauth-callback-required = Paste the full callback URL after signing in.
model-oauth-help = o Open browser · c Copy URL · p Paste callback · Esc Cancel
model-oauth-device-help = o Open browser · c Copy code · u Copy URL · Esc Cancel
model-oauth-callback-help = Enter Submit · Tab Next field · ←→ Cursor · Esc Cancel
model-oauth-connected = ✓ Signed in ({ $account }). Save the provider to finish.
model-oauth-openrouter-ready = ✓ OpenRouter API key provisioned. Save the provider to finish.
model-oauth-openrouter-base-url = OpenRouter browser sign-in requires base URL https://openrouter.ai/api/v1.
model-oauth-required = Complete browser sign-in before saving this provider.
model-oauth-failed = Sign-in failed: { $error }
model-env-name = Environment variable name
model-key = API key
model-key-storage = Saving writes the API key to your user config file as plain text.
model-key-required = Enter an API key.
model-save-provider-and-models = Save and choose models
model-save-provider = Save provider
model-back = Back
model-custom-model = Custom model…
model-select-all = [{ $mark }] Select all ({ $count })
model-provider-selected = { $provider } · { $count } selected
model-select-required = Select at least one model (Space to toggle, Ctrl+A to select all).
model-already-added = Already added
model-save-selected = Add selected models ({ $count })
model-id = Model ID
model-display-name = Display name (optional)
model-context-window = Context window (optional)
model-tool-calling = Tool calling
model-image-input = Image input
model-thinking-support = Thinking supported
model-yes = Yes
model-no = No
model-save-model = Save model
model-effort-default = Default
model-effort-provider-default = Default (provider setting)
picker-current = Current
model-start-test = Start test
model-retry = Retry
model-pick-replacement = Choose replacement model
model-replacement-required = Choose a replacement first
model-confirm-remove = Confirm removal
model-return-picker = Return to model picker
model-select-added = Select added model
model-add-more = Add more models
model-continue-editing = Continue editing
model-discard = Discard changes
model-probe-cost = A short request is sent to this model and may incur charges.
model-remove-summary-one = Remove { $provider } · 1 model
model-remove-summary = Remove { $provider } · { $models } models
model-remove-impact = Remove { $provider } · { $models } models · { $profiles } affected profiles
model-removes-current = Current model: { $model }
model-saving = Saving configuration…
model-testing = Testing connectivity…
model-test-cancelled = Test cancelled
model-config-unavailable = Model configuration is not loaded yet. Retry shortly.
model-catalog-update = Update presets
model-catalog-updated = Model catalog is up to date.
model-catalog-title = Preset catalog
model-catalog-counts = { $providers } providers · { $models } models
model-catalog-updating = Checking for preset updates…
model-catalog-error = Using previous presets. { $error }
model-catalog-local = Local presets only
model-catalog-just-checked = Checked just now
model-catalog-checked = Checked { $minutes } min ago
model-catalog-builtin = Built in
model-catalog-published = Signed
model-catalog-remote = models.dev
model-catalog-user = User preset
model-catalog-deprecated = Deprecated
model-catalog-unavailable = Model catalog is not loaded yet. Retry shortly.
model-invalid-context = Context window must be a positive integer.
model-save-error = Could not save configuration: { $error }
model-thinking-saved = Thinking effort updated
model-test-success = Connection successful ({ $ms } ms)
model-test-auth-error = Authentication failed. Check the credential.
model-test-not-found = Endpoint or model was not found.
model-test-rate-limit = Provider rate limit reached.
model-test-timeout = Connection timed out.
model-test-request-error = Request failed. Check the endpoint, model and provider status.

command-palette = Command palette

completion-empty = (no matches)
completion-open-file = Open file

help-title = Commands & shortcuts

close-overlay = ← / Esc to close

detail-approval = Pending approval details

detail-approval-title = Approval details · { $tool }

detail-approval-body = Risk: { $risk }
    Reason: { $reason }
    Session scope: { $scope }
    Arguments:
    { $args }

approval-allow = Allow

approval-deny = Deny

approval-session = Session: { $scope }

approval-session-short = Session

approval-note = Note

approval-details = Details

approval-note-prompt = Deny reason:

approval-note-hint = Enter Submit  ·  Esc Back

approval-modal-close = ← / Esc Back

queue-next = ⏳ #{ $count } · { $preview } · runs next

queue-paused = ⏸ Paused #{ $count } · { $preview }

queue-resume = [Enter] Resume

queue-clear = [x] Clear

timeline-user = You

timeline-truncated = (Output truncated at the length limit)

timeline-run-duration = { $duration }
timeline-run-tps = { $tps } tok/s
timeline-run-cost-split = { $total } (main { $main } + child { $child })
timeline-run-cache = cache { $rate }%
timeline-run-cache-write = cache write { $tokens }
timeline-run-reasoning = think { $tokens } ({ $rate }%)
timeline-run-reasoning-no-ratio = think { $tokens }

timeline-thought = thought

timeline-web-search = Web search
timeline-web-open = Open page
timeline-web-find = Find on page
timeline-web-running = In progress
timeline-web-sources = Sources
timeline-web-done = Done
timeline-web-failed = Failed
timeline-web-incomplete = Incomplete
timeline-web-more = { $count } more
timeline-thinking = thinking

timeline-tool = tool

timeline-tool-preparing = { $tool } (preparing arguments…)

timeline-running = running

timeline-delegate-waiting = waiting to start
timeline-delegate-step = step { $step } · { $phase }
timeline-delegate-writing = writing

timeline-worker-repeat = { $label } ×{ $count }
timeline-worker-task = Task
timeline-worker-group-summary = Workers  { $finished }/{ $total } finished
timeline-worker-step = step { $step }
timeline-worker-tools = { $count } tools
timeline-worker-tokens = { $tokens } tok
timeline-worker-active-more = +{ $count } active
timeline-worker-failed = worker failed
timeline-worker-op-read = read
timeline-worker-op-search = search
timeline-worker-op-list = list
timeline-worker-op-context = context
timeline-worker-op-edit = edit
timeline-worker-op-workspace = workspace
timeline-worker-op-page = page

timeline-tool-cancelled = cancelled

timeline-tool-done = Done
timeline-tool-partial = Partial
timeline-tool-ops = operations
timeline-tool-committed = committed
timeline-tool-uncommitted = not committed
timeline-tool-unknown = unknown
timeline-tool-verify = Inspect before retry
timeline-tool-entries = entries
timeline-tool-files = files
timeline-tool-hits = hits
timeline-tool-lines = lines
timeline-tool-incomplete = incomplete
timeline-tool-skipped = skipped
timeline-tool-binary = non-text
timeline-tool-unavailable = unavailable
timeline-tool-continued = continued
timeline-tool-limit = capture limit
timeline-tool-preview = preview limited
timeline-tool-failed = failed
timeline-tool-next = next line
timeline-tool-error = error
timeline-tool-advisory = notice

timeline-tool-command = Command
timeline-tool-output = Output
timeline-tool-expand = Details
timeline-tool-collapse = Hide details

timeline-diff-empty = No content changes
timeline-diff-expand = Expand diff
timeline-diff-collapse = Collapse diff

shell-password-prompt = sudo password:

timeline-shell-exit = exit { $code } · { $duration }

timeline-shell-signal = signal

timeline-shell-cancelled = cancelled · { $duration }

timeline-shell-failed = failed: { $error }

timeline-shell-omitted = … { $count } earlier lines omitted (double-click to expand)
