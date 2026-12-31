# Vela README demo — SAVE10 free-shipping bug: Pro (Manager) + Flash (Worker).
#
# Offline & reproducible (records the current-source debug binary by default):
#   cargo build -p vela-tui
#   python3 scripts/demo.py --selftest     # automated offline check (~30s)
#   vhs validate scripts/demo.tape
#   vhs scripts/demo.tape                  # writes doc/assets/demo.gif (1680x1050, 16:10)
# Preview without overwriting the tracked GIF:
#   vhs -o /tmp/vela-demo.gif scripts/demo.tape
# Optional binary override: VELA_DEMO_BIN=/abs/path/to/vela-tui
#
# Real vs simulated: scripts/demo.py runs a localhost scripted chat model (Pro / Flash)
# and launches real Vela with isolated HOME, XDG_CONFIG_HOME and config inside a
# tempfile.TemporaryDirectory (cleaned automatically by Python on exit, never a fixed
# shared /tmp path). Flash's read_only investigation, resumed write run, `edit` commits
# and `shell` unit-test runs all execute for real on integer cents.

Output "doc/assets/demo.gif"

Require python3

Set Shell "bash"
Set FontFamily "MesloLGS NF, WenQuanYi Micro Hei Mono, Noto Color Emoji"
Set FontSize 27
Set LineHeight 1.0
Set Width 1680
Set Height 1050
Set Padding 12
Set BorderRadius 12
Set MarginFill "#000000"
Set WindowBar Colorful
Set WindowBarSize 28
Set Framerate 20
Set TypingSpeed 35ms
Set Theme { "name": "Vela", "black": "#000000", "red": "#f7768e", "green": "#9ece6a", "yellow": "#e0af68", "blue": "#7aa2f7", "purple": "#bb9af7", "cyan": "#7dcfff", "white": "#c0caf5", "brightBlack": "#565f89", "brightRed": "#f7768e", "brightGreen": "#9ece6a", "brightYellow": "#e0af68", "brightBlue": "#7aa2f7", "brightPurple": "#bb9af7", "brightCyan": "#7dcfff", "brightWhite": "#ffffff", "background": "#000000", "foreground": "#e6edf3", "cursor": "#87afff", "selection": "#283457" }

Hide
Type "python3 scripts/demo.py"
Enter
Sleep 3s
Show

# 1. Welcome starfield
Sleep 1.4s

# 2. /model: Manager = Pro, Worker = Flash
Type@45ms "/model"
Sleep 400ms
Enter
Sleep 2.8s
Escape
Sleep 300ms

# 3. Prompt (42 chars — single line on the welcome composer)
Type@30ms "SAVE10 adds $5 shipping to a $50 cart. Fix it."
Sleep 120ms
Enter

# 3b. Guard against wide-screen inline gutter regression (must render ` You ▌ …` on one line)
Wait+Screen@20s /You ▌ SAVE10 adds/

# 4. Pause at each story beat using short tokens that never wrap mid-phrase
# 4a. Read-only investigation worker running (also asserts inline `Vela ▌ I’ll ask…`)
Wait+Screen@30s /Vela ▌ I’ll ask/
Sleep 2.2s

# 4b. Pro's root-cause explanation + resuming the same Flash worker (write)
Wait+Screen@45s /threshold/
Sleep 5.2s

# 4c. Write worker done, Pro verifying
Wait+Screen@45s /rerun/
Sleep 2.2s

# 5. Final summary: title + diff + cutoff table + test result (stream ~1.4s + hold ~7s)
Wait+Screen@45s /5\/5 tests passed/
Sleep 7s

Hide
Type@35ms "/quit"
Sleep 300ms
Enter
Sleep 300ms
