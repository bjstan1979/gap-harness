# gap-search

The search engine behind the `grep` tool: which lines of a text match a pattern.

| Pattern | Engine | Cost |
|---|---|---|
| No lookaround, backreference or atomic group | `regex-automata` over the whole buffer | Linear |
| Lookaround of any width | One pass per lookaround, then an NFA simulation | Linear |
| Backreference, atomic group, possessive quantifier | Backtracker | Stops at a step limit and reports the line as undecided |

For the last two, a regular over-approximation of the pattern first finds
candidate lines at full speed. The exact engine decides only those.

- Patterns that `regex-syntax` accepts keep their meaning. The exception is a
  possessive quantifier such as `a++`, which that parser reads as `(a+)+`.
- Patterns it rejects are read as PCRE. Recursion, conditionals, branch reset
  groups, `\G` and `\X` are reported as unsupported.
- A pattern that names a line break (`\n`, `[\s\S]`, `.` under `(?s)`) matches
  across lines, also over CRLF. `\s` and `[^x]` alone stay within a line.
  In `a\r\nb|c\nd`, the first branch requires CRLF; the second accepts LF or
  CRLF. The same distinction applies within a sequence such as `a\r\nb\nc`.
- `variants` lists other readings of a pattern to explain a miss.

Choosing an engine by pattern features, scanning for literals first and
reporting an exhausted step limit follow ideas from
[regexr](https://github.com/ml-rust/regexr). No code is shared.

Known difference from PCRE2: deeply nested groups that can match the empty
string may differ in atomic groups or next to backreferences. Comparing three
million random pattern and line pairs found 19 such cases.
