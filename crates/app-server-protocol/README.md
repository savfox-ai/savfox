# savfox-app-server-protocol

Defines the JSON-RPC-based protocol used between the Savfox app server and its clients. This crate contains the full set of request/response/notification types for both v1 and v2 of the protocol, along with common shared types such as thread history structures.

The crate supports schema export in multiple formats: JSON Schema and TypeScript type definitions. These are generated via `generate_json()`, `generate_ts()`, and related functions. Generated schema output is intentionally exported on demand and is not meant to be kept as committed source in this repository. The `ExperimentalApi` derive macro (from `savfox-experimental-api-macros`) is used to annotate fields that are part of the experimental API surface.

Protocol types use `schemars` for JSON Schema derivation, `ts-rs` for TypeScript generation, and `serde` for serialization. The crate also provides utilities for reading and writing schema fixture files for testing protocol compatibility.

`generate-ts` records generated files in `.savfox-typescript.json` in the output directory.
Keep this manifest when updating the bindings so obsolete exports can be removed.
When upgrading a pre-manifest CLI export, only bindings with both the generated
header and the ts-rs banner in the protocol directories are migrated.
The generator builds its indexes and runs formatting in a staging directory.
It skips unrelated files and stops if a generated path conflicts with a handwritten file.
