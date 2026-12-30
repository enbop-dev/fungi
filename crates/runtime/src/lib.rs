//! Host implementations of Fungi runtime interfaces for WASI components.

mod execution;

/// Supervise the root task of an isolated WASI service worker.
#[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
pub mod service;

/// Start and manage WASI child tasks through `fungi:runtime/tasks`.
pub mod tasks;
