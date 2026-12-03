//! Language-server registrations over Tower's existing workspace event stream.
//! These patterns select notifications and never install filesystem watches.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use lsp_types::{
    DidChangeWatchedFilesRegistrationOptions, FileChangeType, FileSystemWatcher, GlobPattern,
    OneOf, RegistrationParams, UnregistrationParams, WatchKind,
};
use serde_json::{Value, json};

use super::{Dispatcher, SharedState, Writer, write_framed};

pub(super) const METHOD: &str = "workspace/didChangeWatchedFiles";

struct Watch {
    base: Option<PathBuf>,
    pattern: GlobMatcher,
    kinds: WatchKind,
}

impl Watch {
    fn compile(watcher: FileSystemWatcher) -> Result<Self, ()> {
        let (base, pattern) = match watcher.glob_pattern {
            GlobPattern::String(pattern) => (None, pattern),
            GlobPattern::Relative(pattern) => {
                let uri = match pattern.base_uri {
                    OneOf::Left(folder) => folder.uri,
                    OneOf::Right(uri) => uri,
                };
                let base = url::Url::parse(uri.as_str())
                    .map_err(|_| ())?
                    .to_file_path()?;
                (Some(base), pattern.pattern)
            }
        };
        let pattern = GlobBuilder::new(&pattern)
            .literal_separator(true)
            .build()
            .map_err(|_| ())?
            .compile_matcher();
        Ok(Self {
            base,
            pattern,
            kinds: watcher.kind.unwrap_or_else(WatchKind::all),
        })
    }

    fn matches(&self, path: &Path, project_root: &Path, kind: WatchKind) -> bool {
        if !self.kinds.contains(kind) {
            return false;
        }
        match &self.base {
            Some(base) => path
                .strip_prefix(base)
                .is_ok_and(|rel| self.pattern.is_match(rel)),
            None if Path::new(self.pattern.glob().glob()).is_absolute() => {
                self.pattern.is_match(path)
            }
            None => path
                .strip_prefix(project_root)
                .is_ok_and(|rel| self.pattern.is_match(rel)),
        }
    }
}

#[derive(Default)]
pub(super) struct Registrations(HashMap<String, Vec<Watch>>);

impl Registrations {
    fn register(&mut self, params: Value) -> Result<(), ()> {
        let params: RegistrationParams = serde_json::from_value(params).map_err(|_| ())?;
        let mut batch = Vec::new();
        for registration in params
            .registrations
            .into_iter()
            .filter(|r| r.method == METHOD)
        {
            let options: DidChangeWatchedFilesRegistrationOptions =
                serde_json::from_value(registration.register_options.ok_or(())?).map_err(|_| ())?;
            let watchers = options
                .watchers
                .into_iter()
                .map(Watch::compile)
                .collect::<Result<_, _>>()?;
            batch.push((registration.id, watchers));
        }
        self.0.extend(batch);
        Ok(())
    }

    fn unregister(&mut self, params: Value) -> Result<(), ()> {
        let params: UnregistrationParams = serde_json::from_value(params).map_err(|_| ())?;
        for entry in params
            .unregisterations
            .into_iter()
            .filter(|r| r.method == METHOD)
        {
            self.0.remove(&entry.id);
        }
        Ok(())
    }

    pub(super) fn matches(&self, path: &Path, root: &Path, kind: FileChangeType) -> bool {
        let mask = match kind {
            FileChangeType::CREATED => WatchKind::Create,
            FileChangeType::CHANGED => WatchKind::Change,
            FileChangeType::DELETED => WatchKind::Delete,
            _ => return false,
        };
        self.0
            .values()
            .flatten()
            .any(|w| w.matches(path, root, mask))
    }
}

pub(super) fn install_handlers(dispatcher: &mut Dispatcher, state: &SharedState, writer: &Writer) {
    for (method, update) in [
        (
            "client/registerCapability",
            Registrations::register as fn(&mut Registrations, Value) -> _,
        ),
        ("client/unregisterCapability", Registrations::unregister),
    ] {
        let state = state.clone();
        let writer = writer.clone();
        dispatcher.on_request(
            method,
            Box::new(move |message| {
                let result = {
                    let mut state = state.0.lock().unwrap_or_else(|p| p.into_inner());
                    update(&mut state.watched_files, message["params"].clone())
                };
                let id = &message["id"];
                let reply = match result {
                    Ok(()) => json!({"jsonrpc":"2.0","id":id,"result":null}),
                    Err(()) => json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32602,"message":"Invalid capability registration parameters"
                    }}),
                };
                let _ = write_framed(&writer, &reply);
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registration(id: &str, watcher: Value) -> Value {
        json!({"id": id, "method": METHOD, "registerOptions": {"watchers": [watcher]}})
    }

    #[test]
    fn registration_ids_replace_and_unregister_atomically() {
        let root = Path::new("/workspace");
        let file = root.join("src/lib.rs");
        let mut registrations = Registrations::default();
        let original = registration("sources", json!({"globPattern": "**/*.rs", "kind": 5}));
        registrations
            .register(json!({"registrations":[original]}))
            .unwrap();
        assert!(registrations.matches(&file, root, FileChangeType::CREATED));
        assert!(registrations.matches(&file, root, FileChangeType::DELETED));
        assert!(!registrations.matches(&file, root, FileChangeType::CHANGED));

        let replacement = registration("sources", json!({"globPattern":"**/Cargo.{toml,lock}"}));
        let invalid = registration("bad", json!({"globPattern":"["}));
        assert!(
            registrations
                .register(json!({"registrations":[replacement, invalid]}))
                .is_err()
        );
        assert!(registrations.matches(&file, root, FileChangeType::CREATED));

        registrations
            .register(json!({"registrations":[replacement]}))
            .unwrap();
        let manifest = root.join("nested/Cargo.toml");
        assert!(!registrations.matches(&file, root, FileChangeType::CREATED));
        assert!(registrations.matches(&manifest, root, FileChangeType::CHANGED));
        registrations
            .unregister(json!({"unregisterations":[{"id":"sources","method":METHOD}]}))
            .unwrap();
        assert!(!registrations.matches(&manifest, root, FileChangeType::CHANGED));
    }

    #[cfg(unix)]
    #[test]
    fn relative_patterns_honor_their_own_base_and_path_separators() {
        let root = Path::new("/workspace");
        let uri = "file:///workspace/member%20one";
        for base in [json!(uri), json!({"uri":uri,"name":"member one"})] {
            let mut registrations = Registrations::default();
            let relative = registration(
                "relative",
                json!({"globPattern":{"baseUri":base,"pattern":"src/*.rs"}}),
            );
            let absolute =
                registration("absolute", json!({"globPattern":"/workspace/another/*.go"}));
            registrations
                .register(json!({"registrations":[relative, absolute]}))
                .unwrap();
            let matches =
                |s: &str| registrations.matches(&root.join(s), root, FileChangeType::CHANGED);
            assert!(matches("member one/src/lib.rs"));
            assert!(!matches("src/lib.rs"));
            assert!(!matches("member one/src/deeper/lib.rs"));
            assert!(matches("another/main.go"));
        }
    }
}
