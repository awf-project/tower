//! Adapters layer — concrete implementations of port traits.
//!
//! In-memory test doubles are always compiled in (used by contract test
//! macros). Real infrastructure adapters (sled, std::fs, notify)
//! land in specs 04 / 05 and are conditionally compiled.

pub mod agent_memory_storage;
/// XDG-backed AST index adapter and workspace path helpers (Stage 3a).
///
/// Outbound port: [`crate::ports::AstIndexPort`].
/// Real adapter: [`ast_index::XdgAstIndexAdapter`].
/// In-memory fake: [`InMemoryAstIndex`].
pub mod ast_index;
/// Binary CLI surface (clap, derive).
pub mod cli;
/// Local project configuration (`.tower/config.toml`).
///
/// Infra: reads `std::fs` and parses `toml`. The domain never sees it.
pub mod config;
/// Shared-daemon hub: one daemon per workspace owns the engine; `tower mcp`
/// clients relay stdio over a Unix socket. Pure infrastructure (sockets,
/// processes, framing) — the `domain/` crate is never imported here.
pub mod daemon;
/// Sidecar extension adapter — `SidecarHostAdapter` implementing
/// `ExtensionInstance` over a child process with JSON-RPC 2.0 over stdio (spec 23).
///
/// Capability callbacks are dispatched to `FileSystemPort`, `AstIndexPort`, and
/// `FormatQueuePort` — no privileged path, golden rule preserved.
pub mod extension;
pub mod extension_watch;
/// Host-side format queue and worker pool (spec 13a).
///
/// Outbound capability surface: `host_request_format(path)` → `Accepted | Dropped`.
/// Adapter only (imports `std::fs`, `std::process::Command`); never imported by domain.
pub mod formatter;
pub mod fs;
pub mod in_memory_ast_index;
pub mod in_memory_code_intel;
pub mod in_memory_fs;
pub mod in_memory_storage;
pub mod instructions;
/// MCP JSON-RPC 2.0 stdio transport (spec 10a).
///
/// Protocol plumbing only — tool handlers live in spec 10b, extension tool
/// merging in spec 28. The [`mcp::ToolRegistry`] trait is the seam.
pub mod mcp;
mod path_identity;
pub mod process;
pub mod shell;
pub mod storage;
pub mod watcher;
pub mod workspace_event;

pub use agent_memory_storage::{InMemoryAgentMemoryStorage, SledAgentMemoryStorage};
pub use ast_index::XdgAstIndexAdapter;
pub use extension::{HostDeps as ExtensionHostDeps, SidecarHostAdapter};
pub use fs::RealFs;
pub use in_memory_ast_index::InMemoryAstIndex;
pub use in_memory_code_intel::InMemoryCodeIntel;
pub use in_memory_fs::InMemoryFs;
pub use in_memory_storage::InMemoryStorage;
pub use storage::SledStorageAdapter;
pub use watcher::NotifyWatcherAdapter;

#[cfg(test)]
mod contract_tests;

#[cfg(test)]
pub(crate) mod event_test_support {
    use super::workspace_event::{InMemoryWorkspaceEventStore, SystemClock};
    use crate::domain::{
        EventCursor, ReplayOutcome, RetentionPolicy, SubscriberCheckpoint, SubscriberId,
        WorkspaceEvent, WorkspaceEventDraft, WorkspaceId,
    };
    use crate::ports::{
        RetentionReport, WorkspaceEventService, WorkspaceEventServiceError, WorkspaceEventUseCase,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    pub(crate) struct RecordingWorkspaceEvents {
        inner: WorkspaceEventService,
        pub(crate) calls: AtomicUsize,
        error: Option<WorkspaceEventServiceError>,
    }

    impl RecordingWorkspaceEvents {
        pub(crate) fn failing(
            store: Arc<InMemoryWorkspaceEventStore>,
            error: WorkspaceEventServiceError,
        ) -> Self {
            Self {
                error: Some(error),
                ..Self::new(store)
            }
        }

        pub(crate) fn new(store: Arc<InMemoryWorkspaceEventStore>) -> Self {
            Self {
                inner: WorkspaceEventService::new(
                    store,
                    Arc::new(SystemClock),
                    RetentionPolicy::new(1_000, 10, 3_600).unwrap(),
                ),
                calls: AtomicUsize::new(0),
                error: None,
            }
        }
    }

    impl WorkspaceEventUseCase for RecordingWorkspaceEvents {
        fn record(
            &self,
            workspace_id: &WorkspaceId,
            draft: WorkspaceEventDraft,
        ) -> Result<Option<WorkspaceEvent>, WorkspaceEventServiceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            self.inner.record(workspace_id, draft)
        }

        fn register_subscriber(
            &self,
            workspace_id: &WorkspaceId,
            subscriber_id: SubscriberId,
            cursor: Option<EventCursor>,
        ) -> Result<SubscriberCheckpoint, WorkspaceEventServiceError> {
            self.inner
                .register_subscriber(workspace_id, subscriber_id, cursor)
        }

        fn replay(
            &self,
            workspace_id: &WorkspaceId,
            subscriber_id: &SubscriberId,
            cursor: Option<EventCursor>,
            limit: usize,
        ) -> Result<ReplayOutcome, WorkspaceEventServiceError> {
            self.inner
                .replay(workspace_id, subscriber_id, cursor, limit)
        }

        fn replay_from_recovery(
            &self,
            workspace_id: &WorkspaceId,
            subscriber_id: &SubscriberId,
            cursor: Option<EventCursor>,
            limit: usize,
        ) -> Result<ReplayOutcome, WorkspaceEventServiceError> {
            self.inner
                .replay_from_recovery(workspace_id, subscriber_id, cursor, limit)
        }

        fn acknowledge(
            &self,
            workspace_id: &WorkspaceId,
            subscriber_id: &SubscriberId,
            cursor: EventCursor,
        ) -> Result<SubscriberCheckpoint, WorkspaceEventServiceError> {
            self.inner.acknowledge(workspace_id, subscriber_id, cursor)
        }

        fn run_retention(
            &self,
            workspace_id: &WorkspaceId,
        ) -> Result<RetentionReport, WorkspaceEventServiceError> {
            self.inner.run_retention(workspace_id)
        }
    }
}
