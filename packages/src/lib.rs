//! catcher Rust 工作区根 crate。
//!
//! 仅承载工作区的统一发版版本：release-please 以 `packages/` 为单个 Rust 发版单元，
//! 同步全部成员 crate 的版本、内部依赖 `version` 与 `Cargo.lock`。
//! `publish = false`，不对外发布，也不导出任何 API。
