//! Write ELF cores of the stopped PV guests in a checkpoint, for drgn, crash
//! or gdb with the guest kernel's debug vmlinux (`machinePvKernelDebug`).
//!
//! ```text
//! cargo run --release -p seedbox-machine-pv --example vmcore -- \
//!     CHECKPOINT KERNEL_DIR OUTPUT_DIR [MACHINE...]
//! ```
//!
//! CHECKPOINT is a `seedbox checkpoint` file, or one machine's encoded PV
//! snapshot (a checkpoint body). KERNEL_DIR is the `machinePvKernelDebug`
//! output: the guest kernel's Image, System.map and kernel.config. Each
//! selected machine (all by default) is written to `OUTPUT_DIR/MACHINE.core`;
//! a core is published only once complete and never replaces a file. Any
//! machine that cannot be written fails the command. Nothing is written to
//! the checkpoint. See tools/guest-inspect for the analyzer scripts.

#[cfg(all(seedbox_pv, target_arch = "aarch64"))]
mod export {
    use seedbox_machine::snapshot::DecodeLimits;
    use seedbox_machine_pv::machine::pv::{Kernel, Snapshot};
    use sha2::{Digest, Sha256};
    use std::{
        fs::File,
        io::{BufReader, BufWriter, Read},
        path::{Path, PathBuf},
    };

    type Error = Box<dyn std::error::Error>;
    const MAGIC: &[u8] = b"SBXPVS01";

    /// Compressed bodies decode to far more than the file holds, so the
    /// decoded quotas do not follow its length: a local diagnostic decodes a
    /// guest of up to 1 TiB, and the host's memory is the real bound.
    const DECODED_BYTES: u64 = 1 << 40;

    fn limits(length: u64) -> DecodeLimits {
        DecodeLimits {
            encoded_bytes: length,
            allocation_bytes: DECODED_BYTES,
            collection_items: 1 << 24,
            total_items: 1 << 26,
            string_bytes: 1 << 24,
            blob_bytes: DECODED_BYTES,
        }
    }

    /// Write `name`'s core beside its final path, then publish it there.
    fn write(name: &str, snapshot: &Snapshot, kernel: &Kernel, output: &Path) -> Result<(), Error> {
        let path = output.join(format!("{name}.core"));
        let mut staged = tempfile::Builder::new()
            .prefix(&format!(".{name}.core."))
            .tempfile_in(output)?;
        let info = snapshot.write_vmcore(kernel, &mut BufWriter::new(staged.as_file_mut()))?;
        staged.as_file().sync_all()?;
        staged.persist_noclobber(&path).map_err(|e| e.error)?;
        println!(
            "{}: {} {} pc {:#x}, PHYS_OFFSET {:#x}, {} MiB",
            path.display(),
            info.release,
            info.mode,
            info.pc,
            info.phys_offset,
            info.bytes >> 20
        );
        Ok(())
    }

    /// A machine name as a file name: one plain path component.
    fn file_name(name: &str) -> Result<&str, Error> {
        let plain = !name.is_empty()
            && name != "."
            && name != ".."
            && !name.starts_with('.')
            && !name.contains(['/', '\\', '\0']);
        if plain {
            Ok(name)
        } else {
            Err(format!("machine name {name:?} is not a plain file name").into())
        }
    }

    /// A checkpoint file's `simulation.json`.
    #[derive(serde::Deserialize)]
    struct Manifest {
        format: String,
        sha256: String,
        definition: seedbox_spec::definition::Definition,
    }

    /// `(name, sha256, length)` of each machine body a checkpoint manifest
    /// names, once the manifest matches its own checksum.
    fn machines(text: &str) -> Result<Vec<(String, String, u64)>, Error> {
        let manifest: Manifest = serde_json::from_str(text)?;
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(&manifest.definition)?));
        if manifest.format != "seedbox-checkpoint-v1" || digest != manifest.sha256 {
            return Err("unsupported checkpoint format or manifest checksum mismatch".into());
        }
        let seedbox_spec::definition::Start::Checkpoint {
            manifest: start, ..
        } = &manifest.definition.start
        else {
            return Err("not a checkpoint definition".into());
        };
        let names = start["state"]["world"]["machine_names"]
            .as_array()
            .ok_or("checkpoint lacks machine names")?;
        let bodies = start["machines"]
            .as_array()
            .ok_or("checkpoint lacks machine bodies")?;
        if names.len() != bodies.len() {
            return Err("checkpoint names and bodies differ in number".into());
        }
        names
            .iter()
            .zip(bodies)
            .map(|(name, body)| {
                Ok((
                    file_name(name.as_str().ok_or("machine name")?)?.to_owned(),
                    body["sha256"]
                        .as_str()
                        .ok_or("machine body digest")?
                        .to_owned(),
                    body["length"].as_u64().ok_or("machine body length")?,
                ))
            })
            .collect()
    }

    /// Hashes what it reads, so a body is checked against its digest.
    struct Hashing<R> {
        inner: R,
        hash: Sha256,
        count: u64,
    }
    impl<R: Read> Read for Hashing<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buffer)?;
            self.hash.update(&buffer[..n]);
            self.count += n as u64;
            Ok(n)
        }
    }

    pub fn main() -> Result<(), Error> {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let [checkpoint, kernel, output, selected @ ..] = &arguments[..] else {
            return Err("usage: vmcore CHECKPOINT KERNEL_DIR OUTPUT_DIR [MACHINE...]".into());
        };
        let kernel = Path::new(kernel);
        let kernel = Kernel::new(
            &std::fs::read(kernel.join("Image"))?,
            &std::fs::read_to_string(kernel.join("System.map"))?,
            &std::fs::read_to_string(kernel.join("kernel.config"))?,
        )?;
        let output = PathBuf::from(output);
        std::fs::create_dir_all(&output)?;
        let mut file = BufReader::new(File::open(checkpoint)?);
        let length = file.get_ref().metadata()?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic)?;
        drop(file);
        if magic == MAGIC {
            if !selected.is_empty() {
                return Err("machine names select from a checkpoint file, not a snapshot".into());
            }
            let snapshot = Snapshot::read_from(
                &mut BufReader::new(File::open(checkpoint)?),
                &limits(length),
            )?;
            let name = Path::new(checkpoint)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("machine");
            return write(file_name(name)?, &snapshot, &kernel, &output);
        }
        // A checkpoint file: simulation.json, then objects/<sha256> in order.
        let mut archive = tar::Archive::new(BufReader::new(File::open(checkpoint)?));
        let mut wanted: Vec<(String, String, u64)> = Vec::new();
        let mut failed = 0;
        let mut manifest = false;
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            if path == "simulation.json" {
                let mut text = String::new();
                entry.read_to_string(&mut text)?;
                manifest = true;
                wanted = machines(&text)?;
                if let Some(missing) = selected
                    .iter()
                    .find(|name| !wanted.iter().any(|(known, _, _)| known == *name))
                {
                    return Err(format!("no machine {missing:?} in the checkpoint").into());
                }
                wanted.retain(|(name, _, _)| selected.is_empty() || selected.contains(name));
                continue;
            }
            let Some(digest) = path.strip_prefix("objects/") else {
                continue;
            };
            // Machines in identical states share one body.
            let names: Vec<String> = wanted
                .iter()
                .filter(|(_, sha, _)| sha == digest)
                .map(|(name, _, _)| name.clone())
                .collect();
            if names.is_empty() {
                continue;
            }
            let size = entry.size();
            if wanted
                .iter()
                .any(|(_, sha, length)| sha == digest && *length != size)
            {
                return Err(
                    format!("checkpoint body {digest} has another length than named").into(),
                );
            }
            let mut body = Hashing {
                inner: &mut entry,
                hash: Sha256::new(),
                count: 0,
            };
            let snapshot = Snapshot::read_from(&mut body, &limits(size))?;
            let actual = hex::encode(body.hash.finalize());
            if actual != digest || body.count != size {
                return Err(format!("checkpoint body {digest} is corrupt").into());
            }
            for name in &names {
                if let Err(error) = write(name, &snapshot, &kernel, &output) {
                    eprintln!("{name}: {error}");
                    failed += 1;
                }
            }
            wanted.retain(|(name, _, _)| !names.contains(name));
        }
        if !manifest {
            return Err("not a checkpoint: no simulation.json".into());
        }
        if !wanted.is_empty() {
            return Err("checkpoint lacks a machine body it names".into());
        }
        if failed > 0 {
            return Err(format!("{failed} machine cores could not be written").into());
        }
        Ok(())
    }
}

fn main() {
    #[cfg(all(seedbox_pv, target_arch = "aarch64"))]
    if let Err(error) = export::main() {
        eprintln!("vmcore: {error}");
        std::process::exit(1);
    }
    #[cfg(not(all(seedbox_pv, target_arch = "aarch64")))]
    {
        eprintln!("vmcore: PV guest cores are written on ARM64 hosts");
        std::process::exit(1);
    }
}
