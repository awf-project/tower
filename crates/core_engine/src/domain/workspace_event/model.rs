use std::{
    num::NonZeroU32,
    path::{Component, Path},
};

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::domain::{ContentHash, RelativePath, Timestamp};

#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct WorkspaceId(String);

impl TryFrom<String> for WorkspaceId {
    type Error = WorkspaceEventError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl WorkspaceId {
    pub fn new(value: String) -> Result<Self, WorkspaceEventError> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(WorkspaceEventError::InvalidWorkspaceId);
        }

        Ok(Self(value))
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize)]
pub struct EventId(String);

impl EventId {
    pub fn derive(workspace_id: &WorkspaceId, cursor: EventCursor) -> Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";

        let mut hasher = Sha256::new();
        hasher.update(workspace_id.0.as_bytes());
        hasher.update(cursor.0.to_be_bytes());

        let digest = hasher.finalize();
        let mut encoded = String::with_capacity(digest.len() * 2);
        for byte in digest {
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }

        Self(encoded)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(try_from = "u64")]
pub struct EventCursor(u64);

impl TryFrom<u64> for EventCursor {
    type Error = WorkspaceEventError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl EventCursor {
    pub fn new(value: u64) -> Result<Self, WorkspaceEventError> {
        if value == 0 {
            return Err(WorkspaceEventError::EventCursorZero);
        }

        Ok(Self(value))
    }

    pub(crate) fn get(self) -> u64 {
        self.0
    }

    pub fn checked_next(self) -> Result<Self, WorkspaceEventError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(WorkspaceEventError::EventCursorOverflow)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct SubscriberId(String);

impl TryFrom<String> for SubscriberId {
    type Error = WorkspaceEventError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl SubscriberId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub fn new(value: String) -> Result<Self, WorkspaceEventError> {
        const MAX_BYTES: usize = 255;

        if value.is_empty() {
            return Err(WorkspaceEventError::SubscriberIdEmpty);
        }
        if value.len() > MAX_BYTES {
            return Err(WorkspaceEventError::SubscriberIdTooLong {
                max_bytes: MAX_BYTES,
            });
        }

        Ok(Self(value))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum EventKind {
    Created,
    Updated,
    Deleted,
}

impl EventKind {
    pub fn as_persisted_tag(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Deleted => "deleted",
        }
    }

    pub fn from_persisted_tag(tag: &str) -> Result<Self, WorkspaceEventError> {
        match tag {
            "created" => Ok(Self::Created),
            "updated" => Ok(Self::Updated),
            "deleted" => Ok(Self::Deleted),
            _ => Err(WorkspaceEventError::UnknownEventKindTag),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum EventOrigin {
    TowerMutation,
    ExternalWatcher,
    StartupReconciliation,
}

impl EventOrigin {
    pub fn as_persisted_tag(self) -> &'static str {
        match self {
            Self::TowerMutation => "tower_mutation",
            Self::ExternalWatcher => "external_watcher",
            Self::StartupReconciliation => "startup_reconciliation",
        }
    }

    pub fn from_persisted_tag(tag: &str) -> Result<Self, WorkspaceEventError> {
        match tag {
            "tower_mutation" => Ok(Self::TowerMutation),
            "external_watcher" => Ok(Self::ExternalWatcher),
            "startup_reconciliation" => Ok(Self::StartupReconciliation),
            _ => Err(WorkspaceEventError::UnknownEventOriginTag),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct WorkspaceEvent {
    pub workspace_id: WorkspaceId,
    pub id: EventId,
    pub cursor: EventCursor,
    pub kind: EventKind,
    pub path: RelativePath,
    pub version: Option<ContentHash>,
    pub timestamp: Timestamp,
    pub origin: EventOrigin,
}

#[derive(Deserialize)]
struct SerializedWorkspaceEvent {
    workspace_id: WorkspaceId,
    id: String,
    cursor: EventCursor,
    kind: EventKind,
    path: RelativePath,
    version: Option<ContentHash>,
    timestamp: Timestamp,
    origin: EventOrigin,
}

impl<'de> Deserialize<'de> for WorkspaceEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let persisted = SerializedWorkspaceEvent::deserialize(deserializer)?;
        let id = EventId::derive(&persisted.workspace_id, persisted.cursor);
        if persisted.id != id.as_str() {
            return Err(D::Error::custom(
                "event ID does not match its workspace and cursor",
            ));
        }

        Ok(Self {
            workspace_id: persisted.workspace_id,
            id,
            cursor: persisted.cursor,
            kind: persisted.kind,
            path: persisted.path,
            version: persisted.version,
            timestamp: persisted.timestamp,
            origin: persisted.origin,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct WorkspaceEventDraft {
    pub kind: EventKind,
    pub path: RelativePath,
    pub version: Option<ContentHash>,
    pub timestamp: Timestamp,
    pub origin: EventOrigin,
}

impl WorkspaceEventDraft {
    pub fn new(
        kind: EventKind,
        path: RelativePath,
        version: Option<ContentHash>,
        timestamp: Timestamp,
        origin: EventOrigin,
    ) -> Result<Self, WorkspaceEventError> {
        validate_event_path(&path)?;
        if kind == EventKind::Deleted && version.is_some() {
            return Err(WorkspaceEventError::DeleteEventHasVersion);
        }

        Ok(Self {
            kind,
            path,
            version,
            timestamp,
            origin,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ReplayPage {
    pub events: Vec<WorkspaceEvent>,
    pub requested_after: Option<EventCursor>,
    pub next_cursor: Option<EventCursor>,
    pub has_more: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum HistoryGapKind {
    HistoryPruned,
    SubscriberStateMissing,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HistoryGap {
    pub kind: HistoryGapKind,
    pub requested_after: Option<EventCursor>,
    pub oldest_available: Option<EventCursor>,
    pub recovery_cursor: Option<EventCursor>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ReplayOutcome {
    Page(ReplayPage),
    Gap(HistoryGap),
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SubscriberCheckpoint {
    pub workspace_id: WorkspaceId,
    pub subscriber_id: SubscriberId,
    pub delivered_cursor: Option<EventCursor>,
    pub acknowledged_cursor: Option<EventCursor>,
    pub last_activity: Timestamp,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum RetentionLimit {
    Events,
    Subscribers,
    InactivitySeconds,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub retained_events: NonZeroU32,
    pub subscribers: NonZeroU32,
    pub inactivity_seconds: NonZeroU32,
}

impl RetentionPolicy {
    pub fn new(
        retained_events: u64,
        subscribers: u64,
        inactivity_seconds: u64,
    ) -> Result<Self, WorkspaceEventError> {
        Ok(Self {
            retained_events: retention_value(retained_events, RetentionLimit::Events)?,
            subscribers: retention_value(subscribers, RetentionLimit::Subscribers)?,
            inactivity_seconds: retention_value(
                inactivity_seconds,
                RetentionLimit::InactivitySeconds,
            )?,
        })
    }
}

fn validate_event_path(path: &RelativePath) -> Result<(), WorkspaceEventError> {
    let value = path.as_str();
    let parsed = Path::new(value);

    if parsed.is_absolute()
        || parsed.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(WorkspaceEventError::PathEscapesWorkspace);
    }

    if value.is_empty()
        || value
            .split('/')
            .any(|component| component.is_empty() || component == ".")
        || parsed
            .components()
            .any(|component| component == Component::CurDir)
    {
        return Err(WorkspaceEventError::PathNotNormalized);
    }

    Ok(())
}

fn retention_value(value: u64, field: RetentionLimit) -> Result<NonZeroU32, WorkspaceEventError> {
    if value == 0 {
        return Err(WorkspaceEventError::RetentionLimitZero { field });
    }

    let value =
        u32::try_from(value).map_err(|_| WorkspaceEventError::RetentionLimitOverflow { field })?;
    NonZeroU32::new(value).ok_or(WorkspaceEventError::RetentionLimitZero { field })
}

#[derive(Clone, PartialEq, Eq, Debug, Error)]
pub enum WorkspaceEventError {
    #[error("InvalidWorkspaceId")]
    InvalidWorkspaceId,
    #[error("SubscriberIdEmpty")]
    SubscriberIdEmpty,
    #[error("SubscriberIdTooLong {{ max_bytes: {max_bytes} }}")]
    SubscriberIdTooLong { max_bytes: usize },
    #[error("EventCursorZero")]
    EventCursorZero,
    #[error("EventCursorOverflow")]
    EventCursorOverflow,
    #[error("PathNotNormalized")]
    PathNotNormalized,
    #[error("PathEscapesWorkspace")]
    PathEscapesWorkspace,
    #[error("DeleteEventHasVersion")]
    DeleteEventHasVersion,
    #[error("UnknownEventKindTag")]
    UnknownEventKindTag,
    #[error("UnknownEventOriginTag")]
    UnknownEventOriginTag,
    #[error("RetentionLimitZero {{ field: {field:?} }}")]
    RetentionLimitZero { field: RetentionLimit },
    #[error("RetentionLimitOverflow {{ field: {field:?} }}")]
    RetentionLimitOverflow { field: RetentionLimit },
}
