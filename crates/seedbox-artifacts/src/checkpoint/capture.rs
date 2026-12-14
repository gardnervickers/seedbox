//! Offline capture of a checkpoint and its owned binary assets.
use crate::{
    store::{ContentDigest, ContentStore},
    Error, Result,
};
use seedbox_spec::definition::{Asset, Start};
use std::collections::BTreeMap;
fn asset(d: &ContentDigest) -> Asset {
    Asset(format!("sha256:{}", d.hex()))
}
pub fn capture_start(
    path: &std::path::Path,
    owned: &std::path::Path,
    store: &ContentStore,
) -> Result<Start> {
    capture_start_observed(path, owned, store, &mut |_| Ok(())).map(|(start, _)| start)
}

/// A Driver checkpoint named `name` writes its manifest as
/// `checkpoint-<name>.json` and its bodies in a new directory beside it whose
/// name starts with this prefix.
pub fn bodies_prefix(name: &str) -> String {
    format!("checkpoint-{name}-bodies-")
}

/// Whether `name` is some checkpoint's bodies directory ([`bodies_prefix`]).
pub fn is_bodies_directory(name: &str) -> bool {
    name.strip_prefix("checkpoint-")
        .is_some_and(|rest| rest.contains("-bodies-"))
}

/// Capture with cooperative byte-work observation, including verification passes.
/// An observer error stops capture without returning a partial starting state.
/// Each binary is named by the digest the checkpoint records for it. One whose
/// digest the cache already holds is referenced, not read: a checkpoint names
/// its factory inputs at the run's own paths, and almost all of them are cache
/// objects. Any other binary, such as a captured body or a spawned machine's
/// config the run has not yet retained, must lie inside `owned` and match its
/// recorded digest and length; it is retained and owned by the resources that
/// reference it (`put_reader_owned`).
///
/// Also returns the checkpoint's own body files: those it names in its bodies
/// directory beside the manifest ([`bodies_prefix`]), whether copied now or
/// already in the cache. Factory inputs and other files of the run, such as a
/// spawned machine's configs, are never listed. Once something keeps the
/// start's objects from reclamation, the caller may remove the bodies: a later
/// capture of the same checkpoint finds the objects and reads no file.
pub fn capture_start_observed(
    path: &std::path::Path,
    owned: &std::path::Path,
    store: &ContentStore,
    progress: &mut impl FnMut(u64) -> std::io::Result<()>,
) -> Result<(Start, Vec<std::path::PathBuf>)> {
    progress(0)?;
    let mut manifest: serde_json::Value = serde_json::from_reader(std::fs::File::open(path)?)?;
    let owned = owned.canonicalize()?;
    // The checkpoint's own bodies directories: their prefix, and the
    // directory that holds them and the manifest.
    let bodies = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_prefix("checkpoint-"))
        .map(bodies_prefix)
        .zip(
            path.canonicalize()?
                .parent()
                .map(std::path::Path::to_path_buf),
        );
    struct Walk<'a> {
        owned: &'a std::path::Path,
        store: &'a ContentStore,
        bodies: Option<(String, std::path::PathBuf)>,
        assets: BTreeMap<String, Asset>,
        files: Vec<std::path::PathBuf>,
    }
    impl Walk<'_> {
        /// Whether `path` lies directly in one of the checkpoint's bodies
        /// directories.
        fn body(&self, path: &std::path::Path) -> bool {
            let Some((prefix, directory)) = &self.bodies else {
                return false;
            };
            path.parent().is_some_and(|parent| {
                parent.parent() == Some(directory.as_path())
                    && parent
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(prefix.as_str()))
            })
        }
    }
    fn visit(
        value: &mut serde_json::Value,
        walk: &mut Walk<'_>,
        progress: &mut impl FnMut(u64) -> std::io::Result<()>,
    ) -> Result<()> {
        progress(0)?;
        match value {
            serde_json::Value::Object(values)
                if values.get("sha256").and_then(|v| v.as_str()).is_some()
                    && (values.get("artifact").and_then(|v| v.as_str()).is_some()
                        || values.get("path").and_then(|v| v.as_str()).is_some()) =>
            {
                let key = if values.contains_key("artifact") {
                    "artifact"
                } else {
                    "path"
                };
                let text = values[key].as_str().ok_or_else(|| {
                    Error::Integrity("checkpoint binary path is not a string".into())
                })?;
                let recorded = ContentDigest::try_from(
                    values["sha256"].as_str().unwrap_or_default().to_owned(),
                )?;
                let length = match values.get("length") {
                    None => None,
                    Some(length) => Some(length.as_u64().ok_or_else(|| {
                        Error::Integrity("checkpoint binary length is not a number".into())
                    })?),
                };
                let store = walk.store;
                if let Some(held) = store.cached_length(&recorded)? {
                    // An object the cache holds, such as a factory input, is
                    // named by its digest; the file at `text` is not read.
                    if length.is_some_and(|length| length != held) {
                        return Err(Error::Integrity(format!(
                            "{}: checkpoint binary length differs from its stored object",
                            recorded.hex()
                        )));
                    }
                    store.verify_observed(&recorded, progress)?;
                    // A body of this checkpoint already in the cache, from an
                    // earlier fetch or with the same bytes as another body.
                    if let Ok(path) = std::path::Path::new(text).canonicalize() {
                        if walk.body(&path) {
                            walk.files.push(path);
                        }
                    }
                } else {
                    // Not in the cache: a factory input the cache lost, or a
                    // file of this run. Only the latter can be retained.
                    let unheld = |problem: &dyn std::fmt::Display| {
                        Error::Integrity(format!(
                            "{}: checkpoint binary {text} is not in the store and {problem}",
                            recorded.hex()
                        ))
                    };
                    let path = std::path::Path::new(text)
                        .canonicalize()
                        .map_err(|e| unheld(&format_args!("cannot be read: {e}")))?;
                    if !path.starts_with(walk.owned) {
                        return Err(unheld(&"refers outside its owned execution directory"));
                    }
                    store.put_file_owned_named(&path, &recorded, length, progress)?;
                    if walk.body(&path) {
                        walk.files.push(path);
                    }
                }
                let name = format!("state-{}", walk.assets.len() + 1);
                walk.assets.insert(name.clone(), asset(&recorded));
                values.insert(key.into(), format!("asset:{name}").into());
                for value in values.values_mut() {
                    visit(value, walk, progress)?;
                }
            }
            serde_json::Value::Array(values) => {
                for v in values {
                    visit(v, walk, progress)?;
                }
            }
            serde_json::Value::Object(values) => {
                for v in values.values_mut() {
                    visit(v, walk, progress)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut walk = Walk {
        owned: &owned,
        store,
        bodies,
        assets: BTreeMap::new(),
        files: Vec::new(),
    };
    visit(&mut manifest, &mut walk, progress)?;
    let Walk { assets, files, .. } = walk;
    Ok((Start::Checkpoint { manifest, assets }, files))
}
