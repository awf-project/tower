//! Extension manifest schema — the `extension.toml` structure.
//!
//! An `extension.toml` at the root of a sidecar extension's distribution
//! describes its identity, the process to spawn, when to activate it, the
//! tools it contributes, the events it subscribes to, and the host capabilities
//! it requires.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ManifestValidationError {
    #[error("tool name must not be empty")]
    EmptyToolName,
    #[error("tool '{name}' description must not be empty")]
    EmptyToolDescription { name: String },
    #[error("tool '{name}' input schema must be a JSON object")]
    InvalidInputSchema { name: String },
    #[error("duplicate tool name '{name}'")]
    DuplicateToolName { name: String },
}

/// Parsed contents of an `extension.toml` manifest file.
///
/// # Example (TOML)
///
/// ```toml
/// name    = "ast"
/// version = "0.1.0"
/// command = ["./ast-extension"]
/// activation = "eager"
///
/// [[tools]]
/// name        = "ast_outline"
/// description = "Return the AST outline for a file"
/// schema_json = "{}"
///
/// [events]
/// subscribe = ["event/fileIndexed"]
///
/// [capabilities]
/// required = ["read_file"]
/// ```
///
/// # Example (Rust)
///
/// ```rust
/// use extension_protocol::{Activation, ExtensionManifest};
///
/// let toml = r#"
///     name = "hello"
///     version = "0.1.0"
///     command = ["./hello"]
///     activation = "eager"
/// "#;
/// let m: ExtensionManifest = toml::from_str(toml).unwrap();
/// assert_eq!(m.name, "hello");
/// assert!(matches!(m.activation, Activation::Eager));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    /// Unique extension identifier (snake_case recommended).
    pub name: String,
    /// SemVer version string.
    pub version: String,
    /// Command to spawn the extension process (`argv[0]` + args).
    pub command: Vec<String>,
    /// When to activate the extension.
    #[serde(default)]
    pub activation: Activation,
    #[serde(default)]
    pub reload: ReloadPolicy,
    /// Tools contributed to the MCP registry.
    #[serde(default)]
    pub tools: Vec<ToolDecl>,
    /// Events the extension subscribes to.
    #[serde(default)]
    pub events: EventsSection,
    /// Host capabilities the extension requires.
    #[serde(default)]
    pub capabilities: CapabilitiesSection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReloadPolicy {
    #[default]
    Unsupported,
    Stateless,
}

/// When the host should activate (spawn) an extension.
///
/// # Example
///
/// ```rust
/// use extension_protocol::{Activation, ExtensionManifest};
///
/// let toml = r#"
///     name = "x"
///     version = "0.1.0"
///     command = ["./x"]
///     activation = "eager"
/// "#;
/// let m: ExtensionManifest = toml::from_str(toml).unwrap();
/// assert!(matches!(m.activation, Activation::Eager));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Activation {
    /// Spawn immediately on host startup.
    Eager,
    /// Spawn on first tool invocation or event delivery.
    #[default]
    Lazy,
}

/// Declaration of a single tool contributed by an extension.
///
/// # Example
///
/// ```rust
/// use extension_protocol::ToolDecl;
///
/// let t = ToolDecl {
///     name: "ast_outline".to_owned(),
///     description: "Get AST outline".to_owned(),
///     schema_json: "{}".to_owned(),
/// };
/// assert_eq!(t.name, "ast_outline");
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDecl {
    /// Tool name (prefixed with `tower_<extension>_` by the host at merge time).
    pub name: String,
    /// Human-readable description surfaced to MCP clients.
    pub description: String,
    /// JSON Schema for the tool's input parameters (serialized as a JSON string).
    pub schema_json: String,
}

impl ToolDecl {
    pub fn validate(&self) -> Result<(), ManifestValidationError> {
        if self.name.trim().is_empty() {
            return Err(ManifestValidationError::EmptyToolName);
        }

        if self.description.trim().is_empty() {
            return Err(ManifestValidationError::EmptyToolDescription {
                name: self.name.clone(),
            });
        }

        let schema =
            serde_json::from_str::<serde_json::Value>(&self.schema_json).map_err(|_| {
                ManifestValidationError::InvalidInputSchema {
                    name: self.name.clone(),
                }
            })?;
        if !schema.is_object() {
            return Err(ManifestValidationError::InvalidInputSchema {
                name: self.name.clone(),
            });
        }

        Ok(())
    }
}

impl ExtensionManifest {
    pub fn validate(&self) -> Result<(), ManifestValidationError> {
        let mut tool_names = HashSet::with_capacity(self.tools.len());

        for tool in &self.tools {
            tool.validate()?;
            if !tool_names.insert(tool.name.as_str()) {
                return Err(ManifestValidationError::DuplicateToolName {
                    name: tool.name.clone(),
                });
            }
        }

        Ok(())
    }
}

/// Event subscription section in `extension.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EventsSection {
    /// Event method names the extension subscribes to.
    ///
    /// Example: `["event/fileIndexed", "event/fileChanged"]`.
    #[serde(default)]
    pub subscribe: Vec<String>,
}

/// Capabilities section in `extension.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CapabilitiesSection {
    /// Capability names the extension requires from the host.
    #[serde(default)]
    pub required: Vec<String>,
}

/// A host capability an extension may require.
///
/// The sidecar adapter (spec 23) enforces that only declared capabilities are
/// reachable from a given extension. Undeclared `HostCall` variants are rejected
/// with a [`ProtocolError`](crate::ProtocolError).
///
/// # Example
///
/// ```rust
/// use extension_protocol::Capability;
///
/// let c = Capability::ReadFile;
/// let json = serde_json::to_string(&c).unwrap();
/// let back: Capability = serde_json::from_str(&json).unwrap();
/// assert_eq!(c, back);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// `workspace/readFile` — read file content from the VFS.
    ReadFile,
    /// `workspace/listFiles` — enumerate indexed workspace files.
    ListFiles,
    /// `index/get` — read from the AST index cache.
    IndexGet,
    /// `index/put` — write to the AST index cache.
    IndexPut,
    /// `workspace/requestFormat` — enqueue a file for formatting.
    RequestFormat,
    RequestApplyEdits,
    AgentMemoryStorage,
    /// `log` — emit a log message through the host's logging subsystem.
    Log,
    /// `notify/resourceUpdated` — push a `notifications/resources/updated` event
    /// to subscribed MCP clients (spec 27 O1).
    Notify,
}

impl Capability {
    pub fn from_wire_name(value: &str) -> Option<Self> {
        match value {
            "read_file" => Some(Self::ReadFile),
            "list_files" => Some(Self::ListFiles),
            "index_get" => Some(Self::IndexGet),
            "index_put" => Some(Self::IndexPut),
            "request_format" => Some(Self::RequestFormat),
            "request_apply_edits" => Some(Self::RequestApplyEdits),
            "agent_memory_storage" => Some(Self::AgentMemoryStorage),
            "log" => Some(Self::Log),
            "notify" => Some(Self::Notify),
            _ => None,
        }
    }

    pub fn as_wire_name(&self) -> &'static str {
        match self {
            Self::ReadFile => "read_file",
            Self::ListFiles => "list_files",
            Self::IndexGet => "index_get",
            Self::IndexPut => "index_put",
            Self::RequestFormat => "request_format",
            Self::RequestApplyEdits => "request_apply_edits",
            Self::AgentMemoryStorage => "agent_memory_storage",
            Self::Log => "log",
            Self::Notify => "notify",
        }
    }
}

/// Named event kinds for subscription matching.
///
/// Used by the domain registry (spec 22) to fan-out events to subscribed
/// extensions. String-valued so that future events can be added without an
/// ABI break.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventKind {
    /// `event/fileIndexed`
    FileIndexed,
    /// `event/fileChanged`
    FileChanged,
    /// `event/fileDeleted` (spec 27 EV1).
    FileDeleted,
}

impl EventKind {
    pub fn from_wire_name(value: &str) -> Option<Self> {
        match value {
            "event/fileIndexed" => Some(Self::FileIndexed),
            "event/fileChanged" => Some(Self::FileChanged),
            "event/fileDeleted" => Some(Self::FileDeleted),
            _ => None,
        }
    }

    pub fn as_wire_name(&self) -> &'static str {
        match self {
            Self::FileIndexed => "event/fileIndexed",
            Self::FileChanged => "event/fileChanged",
            Self::FileDeleted => "event/fileDeleted",
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Activation, Capability, ExtensionManifest, ManifestValidationError, ReloadPolicy, ToolDecl,
    };

    fn tool(name: &str, description: &str, schema_json: &str) -> ToolDecl {
        ToolDecl {
            name: name.to_owned(),
            description: description.to_owned(),
            schema_json: schema_json.to_owned(),
        }
    }

    fn manifest(tools: Vec<ToolDecl>) -> ExtensionManifest {
        ExtensionManifest {
            name: "test_extension".to_owned(),
            version: "0.1.0".to_owned(),
            command: vec!["test_extension".to_owned()],
            activation: Activation::Lazy,
            reload: ReloadPolicy::Unsupported,
            tools,
            events: Default::default(),
            capabilities: Default::default(),
        }
    }

    #[test]
    fn empty_tool_name_is_rejected() {
        let declaration = tool(" \t\n", "Search the workspace", "{}");
        let original = declaration.clone();

        let error = declaration.validate().unwrap_err();

        assert_eq!(error, ManifestValidationError::EmptyToolName);
        assert_eq!(error.to_string(), "tool name must not be empty");
        assert_eq!(declaration, original);
    }

    #[test]
    fn empty_tool_description_is_rejected() {
        let invalid = tool("search", " \t\n", "{}");
        let expected = ManifestValidationError::EmptyToolDescription {
            name: "search".to_owned(),
        };

        assert_eq!(invalid.validate().unwrap_err(), expected);

        let error = manifest(vec![tool("read", "Read a file", "{}"), invalid])
            .validate()
            .unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(
            error.to_string(),
            "tool 'search' description must not be empty"
        );
    }

    #[test]
    fn invalid_input_schema_is_rejected() {
        for schema_json in ["{", "42", "[]", "null"] {
            let declaration = tool("search", "Search the workspace", schema_json);
            let error = declaration.validate().unwrap_err();

            assert_eq!(
                error,
                ManifestValidationError::InvalidInputSchema {
                    name: "search".to_owned(),
                }
            );
            assert_eq!(
                error.to_string(),
                "tool 'search' input schema must be a JSON object"
            );
            assert_eq!(
                format!("{error:?}"),
                "InvalidInputSchema { name: \"search\" }"
            );
        }
    }

    #[test]
    fn duplicate_tool_names_are_rejected() {
        let error = manifest(vec![
            tool("search", "Search the workspace", "{}"),
            tool("search", "Search another source", r#"{"type":"object"}"#),
        ])
        .validate()
        .unwrap_err();

        assert_eq!(
            error,
            ManifestValidationError::DuplicateToolName {
                name: "search".to_owned(),
            }
        );
        assert_eq!(error.to_string(), "duplicate tool name 'search'");
    }

    #[test]
    fn object_input_schema_is_accepted() {
        let declaration = tool(
            " search ",
            " Search the workspace ",
            r#"{"type":"object","properties":{}}"#,
        );
        let original = declaration.clone();

        assert_eq!(declaration.validate(), Ok(()));
        assert_eq!(declaration, original);
        assert_eq!(manifest(vec![declaration]).validate(), Ok(()));
        assert_eq!(manifest(Vec::new()).validate(), Ok(()));
    }

    #[test]
    fn request_apply_edits_capability_exists() {
        let capability = Capability::RequestApplyEdits;

        assert_eq!(capability, Capability::RequestApplyEdits);
    }

    #[test]
    fn request_apply_edits_capability_serializes() {
        let json = serde_json::to_string(&Capability::RequestApplyEdits).unwrap();

        assert_eq!(json, "\"request_apply_edits\"");
    }

    #[test]
    fn request_apply_edits_capability_deserializes_from_manifest_value() {
        let capability: Capability = serde_json::from_str("\"request_apply_edits\"").unwrap();

        assert_eq!(capability, Capability::RequestApplyEdits);
    }
}
