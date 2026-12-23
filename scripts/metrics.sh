#!/bin/sh
# 工程质量债务快照：只读、不阻断，用于观察趋势而不是判定失败。
#
# 行数口径（与 doc/coding_standards.md §2.1 一致）：
#   400 行约束的是「生产代码」，即 `#[cfg(test)]` 之外的实现部分；
#   内联测试与 tests/ 下的测试文件单独计量，不占用该额度。
#
# 门禁（scripts/check.sh）回答「有没有退化」，本脚本回答「债务堆到多高了」。

set -eu

cd "$(dirname "$0")/.."

PROD_LIMIT=400
LINT_FREE_HINT="豁免数不设门禁上限，但每次上升都应伴随 reason 说明；持续上升即为拆分信号。"

work=$(mktemp)
over=$(mktemp)
trap 'rm -f "$work" "$over"' EXIT

# 逐文件分类：T = 测试文件，P = 生产文件（附 总行/生产行/测试行）
find core tui -name '*.rs' | while read -r file; do
    case "$file" in
        */tests/* | *_tests.rs | */tests.rs) printf 'T %s %s\n' "$(wc -l <"$file")" "$file" ;;
        *) printf 'P %s %s\n' "$(./scripts/line_split.sh "$file")" "$file" ;;
    esac
done >"$work"

awk -v limit="$PROD_LIMIT" -v overlist="$over" '
    $1 == "P" {
        prod_files++
        prod_lines += $3
        inline_test_lines += $4
        if ($3 > limit) {
            over++
            printf "%d\t%s\n", $3, $5 > overlist
        } else if ($2 > limit) {
            inflated++
        }
    }
    $1 == "T" {
        test_files++
        test_file_lines += $2
        if ($2 > biggest) {
            biggest = $2
            biggest_name = $3
        }
    }
    END {
        printf "生产文件数         : %d（生产行 %d，内联测试行 %d）\n", prod_files, prod_lines, inline_test_lines
        printf "超 %d 行生产代码   : %d\n", limit, over
        printf "被内联测试撑大     : %d（总行超 %d 但生产未超，不计入债务）\n", inflated, limit
        printf "测试文件数         : %d（测试行 %d，最大 %d 行 %s）\n", test_files, test_file_lines, biggest, biggest_name
    }
' "$work"

echo
echo "生产代码超限清单（按生产行降序，前 10 个）:"
sort -rn "$over" | head -10 | awk -F'\t' '{printf "  %6d 行  %s\n", $1, $2}'

echo
echo "其他指标:"
printf '  测试函数数            %s\n' "$(grep -rEo '#\[(tokio::)?test\]' --include='*.rs' core tui | wc -l | tr -d ' ')"
printf '  实时 unsafe 使用      %s（基线恒为 0，由 unsafe_code = forbid 保证）\n' \
    "$(grep -rEo '\bunsafe (impl|fn|\{)' --include='*.rs' core tui | wc -l | tr -d ' ')"
printf '  too_many_lines        %s\n' "$(grep -rEo 'clippy::too_many_lines' --include='*.rs' core tui | wc -l | tr -d ' ')"
printf '  cognitive_complexity  %s\n' "$(grep -rEo 'clippy::cognitive_complexity' --include='*.rs' core tui | wc -l | tr -d ' ')"
printf '  too_many_arguments    %s\n' "$(grep -rEo 'clippy::too_many_arguments' --include='*.rs' core tui | wc -l | tr -d ' ')"

echo
echo "$LINT_FREE_HINT"
