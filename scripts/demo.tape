# Vela TUI Demo Recording Script
# Usage: vhs scripts/demo.tape

Output "doc/assets/demo.gif"

Set Shell "bash"
Set FontFamily "MesloLGS NF, WenQuanYi Micro Hei Mono"
Set FontSize 14
Set LineHeight 1.15
Set Width 1240
Set Height 760
Set Padding 12
Set BorderRadius 10
Set WindowBar Colorful
Set Framerate 30
Set TypingSpeed 65ms
Set Theme { "name": "Vela", "black": "#000000", "red": "#f7768e", "green": "#9ece6a", "yellow": "#e0af68", "blue": "#7aa2f7", "purple": "#bb9af7", "cyan": "#7dcfff", "white": "#c0caf5", "brightBlack": "#565f89", "brightRed": "#f7768e", "brightGreen": "#9ece6a", "brightYellow": "#e0af68", "brightBlue": "#7aa2f7", "brightPurple": "#bb9af7", "brightCyan": "#7dcfff", "brightWhite": "#ffffff", "background": "#000000", "foreground": "#e6edf3", "cursor": "#87afff", "selection": "#283457" }

Hide
Type "export COLORTERM=truecolor && rm -rf /tmp/vela-app && mkdir -p /tmp/vela-app && cd /tmp/vela-app && git init -q && printf 'def divide(a: float, b: float) -> float:\n    return a / b\n\ndef average(nums: list[float]) -> float:\n    return sum(nums) / len(nums)\n' > calc.py && clear"
Enter
Sleep 400ms
Show

# 1. Start Vela (showcases pixel starfield welcome)
Type@130ms "vela"
Sleep 500ms
Enter
Sleep 2.5s

# 2. Short one-line prompt that triggers read -> edit -> test workflow
Type "Fix divide and average in calc.py, add tests, and run them."
Sleep 400ms
Enter

# 3. Wait for completion summary and pause on final view
Wait+Screen@60s /tok\/s/
Sleep 2.5s

Hide
Type "/quit"
Enter
Sleep 500ms
