# Applying patches and recovering from failures

`apply_patch` validates the full patch in memory before creating files or directories. Each hunk sees the previous hunk’s result. A file added earlier can be edited, and a moved file can be edited at its destination. A move to the same path updates the file in place in the plan. A missing source, invalid context or incompatible destination rejects the entire plan.

Targets must be writable regular UTF-8 files or new paths. Existing symbolic links at the target, directories, read-only files and conflicting file and directory targets are rejected. Adding a file or moving to an existing file can replace its content.

The tool stages each replacement in the destination directory and checks the original content again immediately before each change. It installs files before deleting any move sources. Replacing a file can change its identity and break hard links. Avoid concurrent edits during application.

## If the command exits with an error

- A validation failure leaves the working tree unchanged. Fix the reported hunk and retry.
- A `Patch partially applied` error lists applied paths, pending paths and any new directories left behind. Inspect these paths and regenerate the patch against the current files. The tool leaves completed changes in place. Savfox suppresses automatic retries, including retries with additional permissions.
- If the process stops unexpectedly, inspect the working tree and destination directories for staged files before retrying. The tool has no persistent recovery log or cross-file atomicity guarantee.
