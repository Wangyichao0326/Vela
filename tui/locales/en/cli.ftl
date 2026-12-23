cli-help = Usage: vela-tui [OPTIONS] [WORKSPACE]
    { "\u000A" }Options:
      -w, --working-directory <DIR>            Working directory (defaults to cwd)
      -c, --continue                   Resume the most recent session in this directory
      -r, --resume [SESSION]           Resume a session by ID/title (or most recent if omitted)
      -p, --prompt <TEXT>              Run one prompt non-interactively and stream output to stdout
          --tui-config <FILE>          Override tui.toml path
          --core-config <FILE>         Override core.toml path
          --profile <ID>               Override default profile
          --model <PROVIDER/MODEL>     Override default model route
          --policy <MODE>              Override policy mode (interactive|workspace_auto|full_auto)
          --log-level <LEVEL>          Override log level (trace|debug|info|warn|error)
          --session-backend <BACKEND>  Override session backend (sqlite|in_memory)
          --ephemeral                  Use volatile in-memory sessions (alias for --session-backend in_memory)
          --session-db <PATH>          Override SQLite session database path
          --log-dir <DIR>              Override log directory
          --lang <en|zh>               Set the interface language for this process
          --ignore-config              Ignore configuration files and force start with defaults
          --rebuild-config             Back up global config and state, restore defaults, and start
          --check-config               Validate configuration files, print a redacted summary, and exit
          --show-paths                 Print resolved config, session DB, and log paths and exit
      -h, --help                       Print help
      -V, --version                    Print version

cli-unknown-argument = Unknown argument: { $argument }

cli-missing-value = Missing value for { $flag }

cli-invalid-language = Unknown language “{ $language }”. Use en or zh
cli-invalid-profile = Invalid profile identifier “{ $profile }”
cli-invalid-model = Invalid model route “{ $model }”. Use provider/model
cli-invalid-policy = Unknown policy mode “{ $policy }”. Use interactive, workspace_auto, or full_auto
cli-invalid-log-level = Unknown log level “{ $level }”. Use trace, debug, info, warn, or error
cli-invalid-session-backend = Unknown session backend “{ $backend }”. Use sqlite or in_memory
cli-resume-not-found = No matching active session found to resume ({ $target })

cli-core-error = Vela Core error: { $error }
cli-core-config-error = Configuration error at { $error }
    { "\u000A" }Fix the invalid configuration or use --ignore-config to start with defaults. The --rebuild-config option backs up and resets global settings, provider accounts, presets and state.

cli-paths-header = Resolved Vela paths:
cli-path-exists = exists
cli-path-missing = missing
cli-path-required = required
cli-path-unresolved = unavailable

cli-check-ok = Configuration is valid:
cli-state-error = State error: { $error }
cli-input-error = Input error: { $error }
cli-ui-error = Interface error: { $error }
cli-io-error = Terminal or runtime I/O failed: { $error }
