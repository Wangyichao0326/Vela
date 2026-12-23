#!/bin/sh
# 统计单个 .rs 文件的行数构成：总行 / 生产行 / 内联测试行。
#
#   口径：`#[cfg(test)]` 顶层项（通常是文件末尾的 `mod tests`）算测试，其余算生产。
#   Rust 社区格式（rustfmt）保证顶层模块的收尾 `}` 顶格，因此以「顶格 `}`」判定块结束。
#
# 用法：./scripts/line_split.sh <file.rs>  → 输出 "总行 生产行 测试行"

set -eu

awk '
    /^#\[cfg\(test\)\]/ { in_test = 1; test += 1; next }
    {
        if (in_test) {
            test += 1
            if ($0 == "}" || $0 == "} ") { in_test = 0 }
            next
        }
        prod += 1
    }
    END { printf "%d %d %d\n", prod + test, prod, test }
' "$1"
