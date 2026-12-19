# savfox-apply-patch

A library and standalone binary for parsing and applying structured patch files to the local filesystem. The patch format uses `*** Begin Patch` / `*** End Patch` delimiters with support for adding, deleting, updating, and moving files. Update hunks use context-based matching (similar to unified diffs) with fuzzy matching for Unicode punctuation normalization.

The crate exposes `apply_patch()` for direct patch application, `parse_patch()` for parsing patch text into `Hunk` structures, and `unified_diff_from_chunks()` for computing standard unified diffs from parsed chunks. It also provides `maybe_parse_apply_patch_verified()` which validates shell command invocations to determine if they correspond to `apply_patch` calls and pre-computes the resulting file changes without writing to disk.

The `apply_patch` binary is deployed via the arg0 dispatch mechanism (see `savfox-bootstrap`), allowing it to be invoked as a standalone CLI tool without requiring a separate executable installation. The crate includes `APPLY_PATCH_TOOL_INSTRUCTIONS` -- a bundled instruction document describing how LLM agents should use the tool.

## Failure handling

Both verification and execution build an ordered in-memory plan. Invalid hunks leave the filesystem untouched. Execution stages replacements beside their targets and checks each file again before installing it. A multi-file commit can fail partway through. Match `ApplyPatchError::PartialApplication` to inspect the applied paths, pending paths and remaining new directories before deciding what to retry.

See [English](../../docs/en/cli/apply-patch.md) or [中文](../../docs/zh/cli/apply-patch.md) for details.
