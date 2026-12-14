//! Reclaim the owned objects that only deleted resources referenced.
//!
//! Captured checkpoint state and imported binaries are owned objects
//! (`ContentStore::put_*_owned`), kept in the server's session rather than the
//! cache, so a server that crashes or is killed leaves none behind: the next
//! start removes its session. After a deletion, every owned object that no
//! remaining resource, retained input file, checkpoint exported from a remaining
//! source, unreleased checkpoint upload or checkpoint file still streaming
//! names is removed. Reusable inputs
//! (kernels, prepared images and guests) are never owned, so this is not cache
//! pruning. The catalogue remembers what a deletion reclaimed, so a later
//! submission that names it fails at admission; an upload or export that puts
//! the content back clears that record.
//!
//! Work that creates an owned object holds `references` for reading until a
//! resource or one of those registries names it, and so does admission of a
//! submission. Deletion holds it for writing from removing the catalogue entry
//! until the reclaimed content is recorded, so an import or admission sees
//! either the catalogue before the deletion or its finished reclamation. Lock
//! order: `evidence`, then `references`, then `pins`, then the content store.
//! The manager's catalogue lock is never held while taking another, and
//! nothing that holds `references` waits for a resource to complete.
use super::{Error, ExecutionService};
use crate::catalogue;
use seedbox_api::SimulationId;
use seedbox_application::store::ContentDigest;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    sync::RwLockWriteGuard,
};

/// Content an export or an upload pinned until a resource names it.
#[derive(Default)]
pub(super) struct Pins {
    /// Captured state of exported checkpoints, by source and checkpoint: a
    /// fetched branch stays submittable while its source remains.
    exports: BTreeMap<SimulationId, BTreeMap<String, BTreeSet<ContentDigest>>>,
    /// Uploaded checkpoints, with the resources that existed at upload. Each
    /// lasts until a reclamation finds a resource created after it, remaining
    /// or just deleted, that names all its content. One resource can release
    /// several uploads of the same file, so one not yet submitted can be
    /// reclaimed; its submission then fails with the reclaimed error.
    uploads: Vec<(BTreeSet<SimulationId>, BTreeSet<ContentDigest>)>,
    /// The latest exported checkpoint that named each digest, for the error a
    /// submission gets after deletion reclaims it.
    exported: BTreeMap<ContentDigest, (SimulationId, String)>,
    /// Objects of checkpoint files being streamed, by transfer, until each
    /// stream ends.
    transfers: BTreeMap<u64, BTreeSet<ContentDigest>>,
    next_transfer: u64,
    /// Set by `finish_transfers`: no new checkpoint file may stream.
    transfers_finished: bool,
}

/// Keeps a streaming checkpoint file's objects until it is dropped.
pub(super) struct TransferPin<'a> {
    service: &'a ExecutionService,
    id: u64,
}

impl Drop for TransferPin<'_> {
    fn drop(&mut self) {
        let mut pins = self.service.pins.lock().unwrap_or_else(|e| e.into_inner());
        pins.transfers.remove(&self.id);
        self.service.transfer_ended.notify_all();
    }
}

/// Every digest a JSON document names, as `sha256:<hex>` or `<hex>`. Roots may
/// over-approximate: an extra digest only keeps an object longer.
pub(crate) fn digests_in(value: &serde_json::Value, digests: &mut BTreeSet<ContentDigest>) {
    fn add(text: &str, digests: &mut BTreeSet<ContentDigest>) {
        let hex = text.strip_prefix("sha256:").unwrap_or(text);
        if let Ok(digest) = ContentDigest::try_from(hex.to_owned()) {
            digests.insert(digest);
        }
    }
    match value {
        serde_json::Value::String(text) => add(text, digests),
        serde_json::Value::Array(values) => {
            for value in values {
                digests_in(value, digests);
            }
        }
        serde_json::Value::Object(values) => {
            for (key, value) in values {
                add(key, digests);
                digests_in(value, digests);
            }
        }
        _ => {}
    }
}

fn digests_of(value: &impl serde::Serialize) -> Result<BTreeSet<ContentDigest>, Error> {
    let mut digests = BTreeSet::new();
    digests_in(
        &serde_json::to_value(value).map_err(std::io::Error::other)?,
        &mut digests,
    );
    Ok(digests)
}

impl ExecutionService {
    /// For a graceful stop: reclaim what no remaining resource names, then
    /// make what remains cache content, so a saved definition naming it still
    /// resubmits in a later session until eviction removes it. That is a
    /// remaining simulation's content and checkpoints fetched from one. An
    /// upload not yet submitted ends with the session: only the request that
    /// made it had its definition, and the file uploads again. Returns the
    /// promoted digests. Without this call, removing the session removes
    /// every owned object, as it does after a crash.
    pub fn promote_named_content(&self) -> Result<Vec<ContentDigest>, Error> {
        let _evidence = self
            .evidence
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        let references = self.write_references()?;
        self.pins
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?
            .uploads
            .clear();
        self.reclaim_unreferenced(&references, None)?;
        Ok(self.store.promote_owned()?)
    }

    /// Exclude imports, exports, admissions and completions from reclamation.
    pub(super) fn write_references(&self) -> Result<RwLockWriteGuard<'_, ()>, Error> {
        Ok(self
            .references
            .write()
            .map_err(|_| catalogue::Error::StorageFailed)?)
    }

    /// The content each resource (or only `only`) names in the catalogue and
    /// its retained input file.
    pub(super) fn resource_digests(
        &self,
        only: Option<&SimulationId>,
    ) -> Result<BTreeMap<SimulationId, BTreeSet<ContentDigest>>, Error> {
        let mut resources: BTreeMap<SimulationId, BTreeSet<ContentDigest>> = BTreeMap::new();
        for (id, value) in self.manager.content()? {
            if only.is_none_or(|only| *only == id) {
                digests_in(&value, resources.entry(id).or_default());
            }
        }
        for (id, digests) in &mut resources {
            match fs::read(self.root.join("inputs").join(format!("{id}.json"))) {
                Ok(bytes) => digests_in(
                    &serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
                    digests,
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(resources)
    }

    /// Callers hold the evidence lock and `references` for writing. `deleted`
    /// is the resource just deleted with the content it named: it can still
    /// release the upload it was submitted from, and the catalogue records what
    /// its deletion reclaimed.
    pub(super) fn reclaim_unreferenced(
        &self,
        _references: &RwLockWriteGuard<'_, ()>,
        deleted: Option<(&SimulationId, BTreeSet<ContentDigest>)>,
    ) -> Result<Vec<ContentDigest>, Error> {
        let resources = self.resource_digests(None)?;
        let mut roots: BTreeSet<ContentDigest> = resources.values().flatten().cloned().collect();
        let mut pins = self
            .pins
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        pins.exports
            .retain(|source, _| resources.contains_key(source));
        let named: Vec<_> = deleted
            .as_ref()
            .map(|(id, digests)| (*id, digests))
            .into_iter()
            .chain(&resources)
            .collect();
        pins.uploads.retain(|(existing, digests)| {
            !named
                .iter()
                .any(|(id, named)| !existing.contains(*id) && digests.is_subset(named))
        });
        roots.extend(
            pins.exports
                .values()
                .flat_map(|captures| captures.values().flatten())
                .cloned(),
        );
        roots.extend(
            pins.uploads
                .iter()
                .flat_map(|(_, digests)| digests)
                .cloned(),
        );
        roots.extend(pins.transfers.values().flatten().cloned());
        let removed = self.store.reclaim_owned(&roots)?;
        let records: Vec<_> = removed
            .iter()
            .filter_map(|digest| {
                let checkpoint = pins.exported.remove(digest);
                let deleted = deleted.as_ref()?.0.clone();
                let checkpoint = checkpoint
                    .map(|(source, name)| format!("checkpoint {name} of simulation {source}"));
                Some((
                    digest.clone(),
                    catalogue::Reclaimed {
                        checkpoint,
                        deleted,
                    },
                ))
            })
            .collect();
        drop(pins);
        self.manager.reclaimed(records)?;
        Ok(removed)
    }

    /// Callers hold `references` for reading from the capture.
    pub(super) fn pin_export(
        &self,
        id: &SimulationId,
        name: &str,
        start: &seedbox_spec::definition::Start,
    ) -> Result<(), Error> {
        let digests = digests_of(start)?;
        self.manager.restored(&digests)?;
        let mut pins = self
            .pins
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        for digest in &digests {
            pins.exported
                .insert(digest.clone(), (id.clone(), name.to_owned()));
        }
        pins.exports
            .entry(id.clone())
            .or_default()
            .insert(name.to_owned(), digests);
        Ok(())
    }

    /// Pin a checkpoint file's objects while it streams. Reclamation keeps
    /// them; once the pin drops, the next one may remove what nothing else names.
    pub(super) fn pin_transfer(
        &self,
        digests: BTreeSet<ContentDigest>,
    ) -> Result<TransferPin<'_>, Error> {
        let mut pins = self
            .pins
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        if pins.transfers_finished {
            return Err(Error::Bundle(
                "checkpoint export cancelled: the server is stopping".into(),
            ));
        }
        let id = pins.next_transfer;
        pins.next_transfer += 1;
        pins.transfers.insert(id, digests);
        Ok(TransferPin { service: self, id })
    }

    /// Refuse new checkpoint file exports, then wait until every one still
    /// streaming has dropped its pin. A writer outlives its HTTP request when
    /// the client goes away, so shutdown calls this after the HTTP server has
    /// stopped and before the final reclamation; otherwise a pin dropped after
    /// that sweep would leave its objects in the cache for good. Shutdown has
    /// cancelled the writers, so the wait is for each to notice.
    pub fn finish_transfers(&self) -> Result<(), Error> {
        let mut pins = self
            .pins
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        pins.transfers_finished = true;
        while !pins.transfers.is_empty() {
            pins = self
                .transfer_ended
                .wait(pins)
                .map_err(|_| catalogue::Error::StorageFailed)?;
        }
        Ok(())
    }

    /// Callers hold `references` for reading from the import.
    pub(super) fn pin_upload(
        &self,
        definition: &seedbox_spec::definition::Definition,
    ) -> Result<(), Error> {
        let digests = digests_of(definition)?;
        self.manager.restored(&digests)?;
        let existing = self
            .manager
            .read(|catalogue| Ok(catalogue.list().map(|s| s.metadata.id.clone()).collect()))?;
        self.pins
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?
            .uploads
            .push((existing, digests));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_include_prefixed_bare_and_key_digests_only() {
        let a = ContentDigest::of(b"a");
        let b = ContentDigest::of(b"b");
        let c = ContentDigest::of(b"c");
        let value = serde_json::json!({
            "kernel": format!("sha256:{}", a.hex()),
            "nested": [{"sha256": b.hex()}, "sha256:short", 7, null],
            c.hex(): "named by key",
            "upper": a.hex().to_uppercase(),
        });
        let mut digests = BTreeSet::new();
        digests_in(&value, &mut digests);
        assert_eq!(digests, BTreeSet::from([a, b, c]));
    }
}
