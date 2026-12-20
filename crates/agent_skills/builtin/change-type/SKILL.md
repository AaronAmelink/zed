---
name: change-type
description: Change a struct, DTO, type, enum, or function signature and update every place that uses it. Use when the user says "change this dto/struct/type/signature to ...", "add/remove/rename a field", or "change this function to take/return ...".
---

# Change a type and all its uses

1. Locate the definition (`go_to_definition` if the user pointed at a use; otherwise `grep` / `find_path`).
2. Before editing, collect every use with `find_references` on the type, and on each field or parameter that is being renamed, removed, or retyped. Also `grep` for the name in places the language server can miss: serialization names (serde/json tags), SQL, fixtures, tests, docs, and other languages in the repo.
3. Renames: use `rename_symbol` instead of editing by hand.
4. Edit the definition, then every use. For an added required field, update constructors, builders, fixtures, and test data; ask before inventing a default value that has business meaning.
5. Run `diagnostics` on the project. Fix every error the change introduced and repeat until no new errors remain. Leave errors that existed before alone, and mention them.
6. If the type is serialized (API DTO, DB model, config), say whether the wire or storage format changed and what else may need to be migrated.
7. Reply briefly: the files changed, the count of call sites updated, and anything that needs the user's decision.
