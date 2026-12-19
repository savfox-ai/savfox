# savfox-protocol

This crate defines the "types" for the protocol used by Savfox CLI, which includes both "internal types" for communication between `savfox-core` and `savfox-tui`, as well as "external types" used with `savfox app-server`.

This crate should have minimal dependencies.

Ideally, we should avoid "material business logic" in this crate, as we can always introduce `Ext`-style traits to add functionality to types in other crates.

Use `savfox_core::input::prepare_user_input(items)` to prepare a model message from user input. This replaces `ResponseInputItem::from(items)` for vectors of user input. It can read and resize local files. Protocol serialization itself performs no image loading.
