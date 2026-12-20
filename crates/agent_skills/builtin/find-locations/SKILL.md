---
name: find-locations
description: Find where something lives or is used in the codebase. Use when the user asks "find X", "where is X", "what calls X", "where do we handle X", or "list all places that ...".
---

# Find locations

1. If X is a symbol, use `go_to_definition` and `find_references`. Use `grep` for strings, config keys, routes, error messages, or when the language server has no answer. Use `find_path` for files.
2. Narrow before reading: read only the lines around each hit, not whole files.
3. Rank results: the definition first, then the most relevant uses. Drop tests and generated code unless asked.
4. If the `open_locations` tool is available, open the results with it.
5. Reply with a list of `path:line — one-line description`. No other explanation unless asked. If the answer is ambiguous, list the candidates and ask which one.
